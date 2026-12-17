//! Spotify's Canvas, the looping clip behind a song, and the library's
//! playlists for import, read as its web player reads them with the user's
//! `sp_dc` cookie. Token codes are made with a key from the player's script,
//! which Spotify rotates, so a refused code has the page checked for a new
//! script.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use url::Url;

use crate::api::import::{ImportRow, MAX_ROWS};
use crate::http::motion_allowed;
use crate::motion::names::{Candidate, normalised, sure};
use crate::proto;

const PLAYER: &str = "https://open.spotify.com/";
const SCRIPT_PREFIX: &str = "https://open.spotifycdn.com/cdn/build/web-player/web-player.";
const SEARCH: &str = "https://api-partner.spotify.com/pathfinder/v2/query";
const LIKED: &str = "spotify:collection:tracks";
const LIBRARY_PAGE: usize = 50;
/// Far beyond a real library, so a wrong count can't page on for ever.
const MAX_PLAYLISTS: usize = 5000;
const TRACK_PAGE: usize = 100;
/// Speculative parallel pages per wave once page 0 confirms full page size.
const PAGE_WIDTH: usize = 4;
const UNREAD_LIBRARY: &str = "Spotify's library couldn't be read.";
const UNREAD_PLAYLIST: &str = "Spotify's playlist couldn't be read.";
const CANVASES: &str = "https://spclient.wg.spotify.com/canvaz-cache/v0/canvases";
/// How long a read of the player's script stands, found or not.
const BACKOFF: Duration = Duration::from_secs(10 * 60);
/// The script is about 5 MB; the page (300 KB) and every answer are smaller.
const SCRIPT_LIMIT: usize = 16 << 20;
const SCRIPT_OVERLAP: usize = 2 * 1024;
const SCRIPT_BATCH: usize = 32 * 1024;
const MAX_SECRET_BYTES: usize = 256;
const PAGE_LIMIT: usize = 4 << 20;
const SCRIPT_URL_OVERLAP: usize = 256;
const ANSWER_LIMIT: usize = 2 << 20;

/// What the web player's script holds: the newest key its token codes are
/// made with and its queries' hashes, with the script's address, which
/// changes with its content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(Default))]
struct Config {
    version: u64,
    secret: String,
    search: String,
    #[serde(default)]
    script: String,
    /// Import's, none in a config kept from before or a script without them.
    #[serde(default)]
    library: Option<String>,
    #[serde(default)]
    playlist: Option<String>,
    #[serde(default)]
    liked: Option<String>,
    /// Import's were looked for, so a script without them needn't be read
    /// again.
    #[serde(default)]
    imports_sought: bool,
}

/// A playlist in the Spotify library, Liked Songs among them.
#[derive(Debug, Clone, PartialEq)]
pub struct SpotifyPlaylist {
    pub uri: String,
    pub name: String,
    /// Liked Songs' alone, as the library counts no other.
    pub count: Option<u64>,
}

impl SpotifyPlaylist {
    /// A pasted open.spotify.com link or spotify: URI, read here so only the ID
    /// goes out; spotify.link short links stay refused, as resolving one needs another host.
    pub fn from_link(text: &str, name: String) -> Option<Self> {
        let text = text.trim();
        let id = match text.strip_prefix("spotify:playlist:") {
            Some(id) => id.to_owned(),
            None => {
                let url = Url::parse(text).ok()?;
                if url.scheme() != "https" || url.host_str() != Some("open.spotify.com") {
                    return None;
                }
                let mut path = url.path_segments()?.filter(|s| !s.is_empty()).peekable();
                path.next_if(|s| s.starts_with("intl-"));
                match (path.next(), path.next(), path.next()) {
                    (Some("playlist"), Some(id), None) => id.to_owned(),
                    _ => return None,
                }
            }
        };
        let valid = id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric());
        valid.then(|| Self {
            uri: format!("spotify:playlist:{id}"),
            name,
            count: None,
        })
    }
}

/// How many entries a page held, and Spotify's count of them all, as
/// entries that aren't songs are passed over.
struct Page<T> {
    items: Vec<T>,
    read: usize,
    total: usize,
}

#[derive(Clone)]
struct Token {
    bearer: String,
    expires: SystemTime,
    /// The `sp_dc` it was minted with, so another account's is never used.
    cookie: String,
}

#[derive(Clone)]
struct Session {
    config: Config,
    token: Token,
}

#[derive(Default)]
struct State {
    config: Option<Config>,
    /// When the script was last read and whether it held a config: a key
    /// refused after a good read is final, one from before it isn't.
    read: Option<(Instant, bool)>,
    /// Backoff for non-429 server/network scrape errors, separate from `read`
    /// so transient failures never mark Spotify withdrawn.
    network_failed: Option<(Instant, String)>,
    token: Option<Token>,
    /// Spotify refused what was fresh from its script, so it isn't asked
    /// again until signing in or a restart.
    withdrawn: bool,
    /// Bumped by `forget`, so a mint under way then doesn't keep its token.
    generation: u64,
}

pub struct Spotify {
    /// Kept across runs, so a run needn't fetch the script.
    config_file: PathBuf,
    state: Mutex<State>,
    /// One mint at a time, as each may read the script.
    minting: tokio::sync::Mutex<()>,
}

#[derive(Debug)]
pub enum CanvasError {
    /// Spotify took the cookie as signed out, so the app should forget it.
    SignedOut,
    Failed(String),
}

enum Fail {
    NotSession,
    /// Spotify no longer knows a query's hash, or the script had none.
    Moved,
    Parse(&'static str),
    /// For good this run: a key or hash fresh from the script refused, or a
    /// URL off the allowlist.
    Refused(String),
    Status(u16, &'static str),
    Network(String),
}

impl Fail {
    fn sentence(&self) -> String {
        match self {
            Fail::NotSession => "Spotify took the cookie as signed out.".into(),
            Fail::Moved => "Spotify's web player has changed.".into(),
            Fail::Parse(sentence) => (*sentence).into(),
            Fail::Refused(sentence) | Fail::Network(sentence) => sentence.clone(),
            Fail::Status(status, what) => format!("{what} answered {status}."),
        }
    }
}

impl From<Fail> for CanvasError {
    fn from(fail: Fail) -> Self {
        match fail {
            Fail::NotSession => CanvasError::SignedOut,
            fail => CanvasError::Failed(fail.sentence()),
        }
    }
}

impl Spotify {
    pub fn new(config_file: PathBuf) -> Self {
        Self {
            config_file,
            state: Mutex::default(),
            minting: tokio::sync::Mutex::const_new(()),
        }
    }

    /// The song's Canvas MP4 with the cookie's sp_dc value: Ok(None) when
    /// Spotify surely has none.
    pub async fn canvas(
        &self,
        client: &reqwest::Client,
        cookie: &str,
        title: &str,
        artists: &[String],
        album: Option<&str>,
        duration: Option<u32>,
    ) -> Result<Option<Url>, CanvasError> {
        if self.state().withdrawn {
            return Err(CanvasError::Failed(
                "Spotify refused Canvas earlier this run.".into(),
            ));
        }
        let Some(artist) = artists.first() else {
            return Ok(None);
        };
        if normalised(title).is_empty() || normalised(artist).is_empty() {
            return Ok(None);
        }
        let looked_up = self
            .signed_in(client, cookie, true, |session| async move {
                lookup(client, &session, title, artist, album, duration).await
            })
            .await;
        looked_up.map_err(|fail| {
            if matches!(fail, Fail::Refused(_) | Fail::Status(401, _) | Fail::Moved) {
                self.state().withdrawn = true;
            }
            fail.into()
        })
    }

    /// The library's playlists, Liked Songs among them; asked for by the
    /// user, so neither held back by Canvas's refusals nor counted in them.
    pub async fn playlists(
        &self,
        client: &reqwest::Client,
        cookie: &str,
    ) -> Result<Vec<SpotifyPlaylist>, CanvasError> {
        let listed = self.signed_in(client, cookie, false, |session| async move {
            let hash = session.config.library.as_deref();
            let read = pages(MAX_PLAYLISTS, LIBRARY_PAGE, UNREAD_LIBRARY, |offset| {
                // Liked Songs and playlists in folders listed with the rest.
                let variables = json!({
                    "filters": ["Playlists"], "order": null, "textFilter": null,
                    "features": ["LIKED_SONGS"], "limit": LIBRARY_PAGE, "offset": offset,
                    "flatten": true, "folderUri": null, "includeFoldersWhenFlattening": true,
                });
                let session = &session;
                async move {
                    let answer = pathfinder(client, session, "libraryV3", hash, variables).await?;
                    library(&answer).ok_or(Fail::Parse(UNREAD_LIBRARY))
                }
            });
            read.await.map(|(playlists, _)| playlists)
        });
        Ok(listed.await?)
    }

    /// A playlist's songs, with whether there were more than a playlist
    /// holds.
    pub async fn rows(
        &self,
        client: &reqwest::Client,
        cookie: &str,
        uri: &str,
    ) -> Result<(Vec<ImportRow>, bool), CanvasError> {
        let read = self.signed_in(client, cookie, false, |session| async move {
            let query = TrackQuery::new(uri, &session.config);
            pages(MAX_ROWS, TRACK_PAGE, UNREAD_PLAYLIST, |offset| {
                let (session, query) = (&session, &query);
                async move {
                    let mut variables = query.variables.clone();
                    variables["offset"] = offset.into();
                    variables["limit"] = TRACK_PAGE.into();
                    let answer =
                        pathfinder(client, session, query.operation, query.hash, variables).await?;
                    query.tracks(&answer).ok_or(Fail::Parse(UNREAD_PLAYLIST))
                }
            })
            .await
        });
        Ok(read.await?)
    }

    /// `work` with a session, run again once with a fresh token should
    /// Spotify refuse the one it had, or with a fresh script should it no
    /// longer know a query.
    async fn signed_in<T, F: Future<Output = Result<T, Fail>>>(
        &self,
        client: &reqwest::Client,
        cookie: &str,
        allow_backoff: bool,
        work: impl Fn(Session) -> F,
    ) -> Result<T, Fail> {
        let mut stale = None;
        let mut retried = false;
        loop {
            let session = self
                .session(client, cookie, stale.as_ref(), allow_backoff)
                .await?;
            let (config, bearer) = (session.config.clone(), session.token.bearer.clone());
            match work(session).await {
                Err(Fail::Moved) if !retried => stale = Some(config),
                // A token can lapse before its time, so a fresh one is tried.
                Err(Fail::Status(401, _)) if !retried => {
                    self.state().token.take_if(|token| token.bearer == bearer);
                }
                done => return done,
            }
            retried = true;
        }
    }

    /// Mints a token with the cookie, failing unless Spotify answers it
    /// signed in; for the sign-in window.
    pub async fn check(&self, client: &reqwest::Client, cookie: &str) -> Result<(), CanvasError> {
        let _minting = self.minting.lock().await;
        self.mint(client, cookie, None, false).await?;
        let mut state = self.state();
        state.withdrawn = false;
        state.network_failed = None;
        Ok(())
    }

    /// Drops the token, as on signing in or out.
    pub fn forget(&self) {
        let mut state = self.state();
        state.token = None;
        state.withdrawn = false;
        state.network_failed = None;
        state.generation += 1;
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The token held for this cookie, unless lapsed or under `stale`, a
    /// config Spotify's search no longer takes.
    fn cached(&self, cookie: &str, stale: Option<&Config>) -> Option<Session> {
        let state = self.state();
        let config = state.config.as_ref().filter(|&c| Some(c) != stale)?;
        let token = state
            .token
            .as_ref()
            .filter(|token| token.cookie == cookie && token.expires > SystemTime::now())?;
        Some(Session {
            config: config.clone(),
            token: token.clone(),
        })
    }

    async fn session(
        &self,
        client: &reqwest::Client,
        cookie: &str,
        stale: Option<&Config>,
        allow_backoff: bool,
    ) -> Result<Session, Fail> {
        if let Some(session) = self.cached(cookie, stale) {
            return Ok(session);
        }
        let _minting = self.minting.lock().await;
        // Another caller may have minted while this one waited.
        if let Some(session) = self.cached(cookie, stale) {
            return Ok(session);
        }
        self.mint(client, cookie, stale, allow_backoff).await
    }

    /// Under `minting`.
    async fn mint(
        &self,
        client: &reqwest::Client,
        cookie: &str,
        stale: Option<&Config>,
        allow_backoff: bool,
    ) -> Result<Session, Fail> {
        let generation = self.state().generation;
        // Only a stale config was to be had, so the query itself moved.
        let Some(mut config) = self.config(client, stale, allow_backoff).await? else {
            return Err(Fail::Refused(Fail::Moved.sentence()));
        };
        let token = loop {
            match token(client, Some(cookie), &config).await {
                // A code refused may mean a newer key.
                Err(Fail::Status(status @ (400 | 401 | 403), _)) => {
                    let Some(fresh) = self.config(client, Some(&config), allow_backoff).await?
                    else {
                        // Refused with the script's own key: unauthorised
                        // means the cookie no longer signs in.
                        return Err(if status == 401 {
                            Fail::NotSession
                        } else {
                            Fail::Refused(format!(
                                "Spotify refused its web player's key ({status})."
                            ))
                        });
                    };
                    config = fresh;
                }
                token => break token?,
            }
        };
        let mut state = self.state();
        if state.generation == generation {
            state.token = Some(token.clone());
        }
        Ok(Session { config, token })
    }

    /// The config held unless `stale`, else last run's, else the script's;
    /// None when the script was just read and holds only `stale`.
    async fn config(
        &self,
        client: &reqwest::Client,
        stale: Option<&Config>,
        allow_backoff: bool,
    ) -> Result<Option<Config>, Fail> {
        {
            let mut state = self.state();
            if state.config.is_none() {
                state.config = self.load();
            }
            if let Some(config) = state.config.as_ref().filter(|&c| Some(c) != stale) {
                return Ok(Some(config.clone()));
            }
            if let Some((at, found)) = state.read
                && at.elapsed() < BACKOFF
            {
                return match found {
                    true => Ok(None),
                    false => Err(Fail::Parse(
                        "Spotify's player script was unreadable moments ago.",
                    )),
                };
            }
            if allow_backoff
                && let Some((at, message)) = &state.network_failed
                && at.elapsed() < BACKOFF
            {
                return Err(Fail::Network(message.clone()));
            }
        }
        let read = self.scrape(client).await;
        let mut state = self.state();
        match read {
            Ok(fresh) => {
                state.read = Some((Instant::now(), true));
                state.network_failed = None;
                state.config = Some(fresh.clone());
                Ok(Some(fresh).filter(|fresh| Some(fresh) != stale))
            }
            Err(fail) => {
                // Back off on parse, mid-request and non-429 server errors so a
                // flaky link won't keep pulling the 5 MB script.
                if matches!(fail, Fail::Parse(_) | Fail::Refused(_)) {
                    state.read = Some((Instant::now(), false));
                } else if should_back_off_network(&fail) {
                    state.network_failed = Some((Instant::now(), fail.sentence()));
                }
                Err(fail)
            }
        }
    }

    fn load(&self) -> Option<Config> {
        crate::settings::read_json(&self.config_file)
    }

    /// The script's config, without downloading it again while the page
    /// names the one the held config came from.
    async fn scrape(&self, client: &reqwest::Client) -> Result<Config, Fail> {
        let response = send(client.get(PLAYER), "Spotify's web player").await?;
        let script = stream_script_url(response, PAGE_LIMIT)
            .await?
            .ok_or(Fail::Parse("Spotify's player script wasn't found."))?;
        if !motion_allowed(&script) {
            return Err(Fail::Refused(
                "Spotify's player script is on a host Lily doesn't use.".into(),
            ));
        }
        // Read again should the held one be from before import.
        let held = self.state().config.clone();
        if let Some(held) =
            held.filter(|held| held.script == script.as_str() && held.imports_sought)
        {
            return Ok(held);
        }
        let response = send(client.get(script.clone()), "Spotify's player script").await?;
        let config = Config {
            script: script.into(),
            ..stream_script_config(response, SCRIPT_LIMIT)
                .await?
                .ok_or_else(|| Fail::Refused("Spotify's player script held no key.".into()))?
        };
        let (file, saved) = (self.config_file.clone(), config.clone());
        let _ = tokio::task::spawn_blocking(move || {
            if let Some(dir) = file.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            crate::settings::save_json(&file, &saved, "Spotify's player config");
        })
        .await;
        Ok(config)
    }
}

/// Back off on mid-request and non-429 server errors, never local offline or rate-limit holds.
fn should_back_off_network(fail: &Fail) -> bool {
    should_back_off_network_with(
        fail,
        crate::platform::network::offline(),
        crate::http::held("open.spotify.com") || crate::http::held("open.spotifycdn.com"),
    )
}

fn should_back_off_network_with(fail: &Fail, offline: bool, host_held: bool) -> bool {
    match fail {
        Fail::Status(429 | 503, _) => false,
        Fail::Status(_, _) => true,
        Fail::Network(_) => !offline && !host_held,
        Fail::NotSession | Fail::Moved | Fail::Parse(_) | Fail::Refused(_) => false,
    }
}

async fn send(
    request: reqwest::RequestBuilder,
    what: &'static str,
) -> Result<reqwest::Response, Fail> {
    let unreachable = |e: String| Fail::Network(format!("{what} couldn't be reached: {e}"));
    let response = crate::http::send_unless_busy(request)
        .await
        .map_err(unreachable)?;
    let status = response.status();
    if !status.is_success() {
        return Err(Fail::Status(status.as_u16(), what));
    }
    Ok(response)
}

/// Checks the status, and words a failure without the URL, which may carry a
/// token code.
async fn fetch(
    request: reqwest::RequestBuilder,
    what: &'static str,
    limit: usize,
) -> Result<Vec<u8>, Fail> {
    let unreachable = |e: String| Fail::Network(format!("{what} couldn't be reached: {e}"));
    let response = send(request, what).await?;
    crate::http::body(response, limit)
        .await
        .map_err(unreachable)
}

/// A token for the cookie, or an anonymous one without.
async fn token(
    client: &reqwest::Client,
    cookie: Option<&str>,
    config: &Config,
) -> Result<Token, Fail> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let code = totp(&key_from_secret(&config.secret), now);
    let address = format!(
        "{PLAYER}api/token?reason=init&productType=web-player&totp={code}&totpServer={code}&totpVer={}",
        config.version
    );
    let mut request = client.get(address);
    if let Some(cookie) = cookie {
        request = request.header(reqwest::header::COOKIE, format!("sp_dc={cookie}"));
    }
    let unread = || Fail::Parse("Spotify's token answer couldn't be read.");
    let answer: Value =
        serde_json::from_slice(&fetch(request, "Spotify's token", ANSWER_LIMIT).await?)
            .map_err(|_| unread())?;
    if cookie.is_some() && answer["isAnonymous"].as_bool() == Some(true) {
        return Err(Fail::NotSession);
    }
    let bearer = answer["accessToken"].as_str().ok_or_else(unread)?;
    // Dropped a minute early, so none lapses mid-request.
    let expires = answer["accessTokenExpirationTimestampMs"]
        .as_f64()
        .and_then(|ms| Duration::try_from_secs_f64(ms / 1000.0).ok())
        .and_then(|since| UNIX_EPOCH.checked_add(since))
        .and_then(|at| at.checked_sub(Duration::from_secs(60)))
        .ok_or_else(unread)?;
    Ok(Token {
        bearer: bearer.to_owned(),
        expires,
        cookie: cookie.unwrap_or_default().to_owned(),
    })
}

/// The song's Canvas through `session`, None when Spotify surely has none.
async fn lookup(
    client: &reqwest::Client,
    session: &Session,
    title: &str,
    artist: &str,
    album: Option<&str>,
    duration: Option<u32>,
) -> Result<Option<Url>, Fail> {
    let found = search(client, &format!("{title} {artist}"), session).await?;
    let uris = sure(&found, title, artist, album, duration);
    if uris.is_empty() {
        return Ok(None);
    }
    canvas_for(client, &uris, &session.token.bearer).await
}

async fn search(
    client: &reqwest::Client,
    query: &str,
    session: &Session,
) -> Result<Vec<Candidate>, Fail> {
    let variables = json!({
        "query": query, "limit": 5, "numberOfTopResults": 6, "offset": 0,
        "includeAuthors": false, "includeEpisodeContentRatingsV2": false,
    });
    let hash = Some(session.config.search.as_str());
    let answer = pathfinder(client, session, "searchSuggestions", hash, variables).await?;
    candidates(&answer).ok_or(Fail::Parse("Spotify's search answer couldn't be read."))
}

/// A persisted query, `Moved` once Spotify no longer knows its hash or the
/// script had none.
async fn pathfinder(
    client: &reqwest::Client,
    session: &Session,
    operation: &str,
    hash: Option<&str>,
    variables: Value,
) -> Result<Value, Fail> {
    let body = json!({
        "operationName": operation,
        "variables": variables,
        "extensions": {"persistedQuery": {"version": 1, "sha256Hash": hash.ok_or(Fail::Moved)?}},
    });
    let request = client
        .post(SEARCH)
        .bearer_auth(&session.token.bearer)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header("App-Platform", "WebPlayer")
        .body(body.to_string());
    let data = match fetch(request, "Spotify's web player", ANSWER_LIMIT).await {
        // Spotify answers a hash it no longer knows with 412 "Invalid query hash".
        Err(Fail::Status(400 | 412, _)) => return Err(Fail::Moved),
        data => data?,
    };
    let answer: Value = serde_json::from_slice(&data)
        .map_err(|_| Fail::Parse("Spotify's answer couldn't be read."))?;
    let moved = answer["errors"].as_array().is_some_and(|errors| {
        errors.iter().any(|error| {
            error["message"]
                .as_str()
                .is_some_and(|message| message.contains("PersistedQueryNotFound"))
        })
    });
    if moved {
        return Err(Fail::Moved);
    }
    Ok(answer)
}

/// The library's playlists and Liked Songs, folders passed over; None for an
/// answer in another shape.
fn library(answer: &Value) -> Option<Page<SpotifyPlaylist>> {
    page(answer.pointer("/data/me/libraryV3")?, |entry| {
        let data = entry.pointer("/item/data")?;
        let uri = data["uri"].as_str()?;
        if data["__typename"].as_str() != Some("Playlist") && uri != LIKED {
            return None;
        }
        Some(SpotifyPlaylist {
            uri: uri.to_owned(),
            name: data["name"].as_str()?.to_owned(),
            count: data["count"].as_u64(),
        })
    })
}

/// A page of a list, every entry counting toward the next page's offset
/// whether read or passed over.
fn page<T>(list: &Value, item: impl Fn(&Value) -> Option<T>) -> Option<Page<T>> {
    let entries = list["items"].as_array()?;
    Some(Page {
        items: entries.iter().filter_map(item).collect(),
        read: entries.len(),
        total: usize::try_from(list["totalCount"].as_u64()?).ok()?,
    })
}

async fn maybe<F: Future>(fut: Option<F>) -> Option<F::Output> {
    match fut {
        Some(f) => Some(f.await),
        None => None,
    }
}

/// From the first entry until Spotify's count or `cap` items, fetching 4-way
/// parallel waves after page 0 with sequential fallback on any short page.
async fn pages<T, F: Future<Output = Result<Page<T>, Fail>>>(
    cap: usize,
    expected_page: usize,
    unread: &'static str,
    mut fetch: impl FnMut(usize) -> F,
) -> Result<(Vec<T>, bool), Fail> {
    let first = fetch(0).await?;
    let mut items = first.items;
    let mut offset = first.read;
    let mut total = first.total;
    let whole = offset >= total;
    if whole || items.len() >= cap {
        let cut = !whole || items.len() > cap;
        items.truncate(cap);
        return Ok((items, cut));
    }
    if first.read == 0 {
        return Err(Fail::Parse(unread));
    }
    let step = first.read;
    let mut sequential = expected_page == 0 || step < expected_page;
    loop {
        let wave_len = if sequential {
            1
        } else {
            let to_total = total.saturating_sub(offset).div_ceil(step);
            let to_cap = cap.saturating_sub(items.len()).div_ceil(step);
            PAGE_WIDTH.min(to_total).min(to_cap).max(1)
        };
        let f0 = Some(fetch(offset));
        let f1 = (wave_len > 1).then(|| fetch(offset + step));
        let f2 = (wave_len > 2).then(|| fetch(offset + step * 2));
        let f3 = (wave_len > 3).then(|| fetch(offset + step * 3));
        let (r0, r1, r2, r3) = tokio::join!(maybe(f0), maybe(f1), maybe(f2), maybe(f3));
        for res in [r0, r1, r2, r3].into_iter().flatten() {
            let page = res?;
            items.extend(page.items);
            offset += page.read;
            total = page.total;
            let whole = offset >= total;
            if whole || items.len() >= cap {
                let cut = !whole || items.len() > cap;
                items.truncate(cap);
                return Ok((items, cut));
            }
            // Ending there would import part unseen, and asking again never ends.
            if page.read == 0 {
                return Err(Fail::Parse(unread));
            }
            // A short or long page invalidates later speculative offsets in this wave.
            if !sequential && page.read != step {
                sequential = true;
                break;
            }
        }
    }
}

/// Liked Songs' query or a playlist's, as they differ in name, variables and
/// the answer's shape.
struct TrackQuery<'a> {
    operation: &'static str,
    hash: Option<&'a str>,
    variables: Value,
    /// Where the songs sit in the answer, and the key each one's data is under.
    list: &'static str,
    entry: &'static str,
}

impl<'a> TrackQuery<'a> {
    fn new(uri: &str, config: &'a Config) -> Self {
        if uri == LIKED {
            Self {
                operation: "fetchLibraryTracks",
                hash: config.liked.as_deref(),
                variables: json!({}),
                list: "/data/me/library/tracks",
                entry: "track",
            }
        } else {
            Self {
                operation: "fetchPlaylistContents",
                hash: config.playlist.as_deref(),
                // Episodes are skipped by `row()`, so omit their content-rating metadata.
                variables: json!({"uri": uri, "includeEpisodeContentRatingsV2": false}),
                list: "/data/playlistV2/content",
                entry: "itemV2",
            }
        }
    }

    /// Local files, episodes and songs gone from Spotify passed over; None
    /// for an answer in another shape.
    fn tracks(&self, answer: &Value) -> Option<Page<ImportRow>> {
        page(answer.pointer(self.list)?, |entry| {
            row(entry.get(self.entry)?.get("data")?)
        })
    }
}

/// Artists joined as Exportify joins them.
fn row(track: &Value) -> Option<ImportRow> {
    if track["__typename"].as_str() != Some("Track") {
        return None;
    }
    let artists = track.pointer("/artists/items").and_then(Value::as_array);
    let artist: Vec<&str> = (artists.into_iter().flatten())
        .filter_map(|a| a.pointer("/profile/name")?.as_str())
        .collect();
    // A playlist's songs name it `trackDuration`, Liked Songs `duration`.
    let milliseconds = (track.pointer("/trackDuration/totalMilliseconds"))
        .or_else(|| track.pointer("/duration/totalMilliseconds"))
        .and_then(Value::as_f64);
    let album = track.pointer("/albumOfTrack/name").and_then(Value::as_str);
    ImportRow::checked(
        track["name"].as_str()?.to_owned(),
        artist.join(", "),
        album.unwrap_or_default().to_owned(),
        milliseconds.map(|ms| ms / 1000.0),
        None,
    )
}

/// The tracks among the top results; None for an answer in another shape, so
/// it isn't taken for none.
fn candidates(answer: &Value) -> Option<Vec<Candidate>> {
    let items = answer
        .pointer("/data/searchV2/topResultsV2/itemsV2")?
        .as_array()?;
    let text = |value: &Value, path: &str| value.pointer(path)?.as_str().map(str::to_owned);
    Some(
        items
            .iter()
            .filter_map(|item| {
                let track = item.pointer("/item/data")?;
                if track["__typename"].as_str() != Some("Track") {
                    return None;
                }
                let artists = track.pointer("/artists/items").and_then(Value::as_array);
                Some(Candidate {
                    id: text(track, "/uri")?,
                    name: text(track, "/name")?,
                    artists: artists
                        .into_iter()
                        .flatten()
                        .filter_map(|artist| text(artist, "/profile/name"))
                        .collect(),
                    album: text(track, "/albumOfTrack/name"),
                    seconds: track
                        .pointer("/duration/totalMilliseconds")
                        .and_then(Value::as_f64)
                        .map(|ms| ms / 1000.0),
                })
            })
            .collect(),
    )
}

/// One request for every match; the first of them, in order, with a looping
/// video.
async fn canvas_for(
    client: &reqwest::Client,
    uris: &[String],
    bearer: &str,
) -> Result<Option<Url>, Fail> {
    let request = client
        .post(CANVASES)
        .bearer_auth(bearer)
        .header(reqwest::header::CONTENT_TYPE, "application/x-protobuf")
        .header(reqwest::header::ACCEPT, "application/protobuf")
        .body(canvas_request(uris));
    let canvases = canvases(&fetch(request, "Spotify's Canvas", ANSWER_LIMIT).await?)
        .ok_or(Fail::Parse("Spotify's Canvas answer couldn't be read."))?;
    Ok(uris.iter().find_map(|uri| canvases.get(uri)).cloned())
}

/// The value from what the user or the sign-in window gives: trims, strips
/// "sp_dc=", and refuses anything that could end or split a header.
pub fn cookie_value(text: &str) -> Option<String> {
    let text = text.trim();
    let value = text.strip_prefix("sp_dc=").unwrap_or(text);
    let safe = |byte: u8| (0x21..0x7f).contains(&byte) && byte != b';' && byte != b',';
    (!value.is_empty() && value.bytes().all(safe)).then(|| value.to_owned())
}

/// Streams Spotify's web-player page and stops as soon as the main script URL appears.
async fn stream_script_url(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Option<Url>, Fail> {
    let mut read = 0;
    let mut scan = ScriptUrlScan::default();
    while let Some(chunk) = response.chunk().await.map_err(|e| {
        Fail::Network(format!(
            "Spotify's web player couldn't be reached: {}",
            e.without_url()
        ))
    })? {
        if chunk.is_empty() {
            continue;
        }
        let remaining = limit.saturating_sub(read);
        if remaining == 0 {
            return Ok(None);
        }
        let hit_limit = chunk.len() >= remaining;
        let slice = &chunk[..chunk.len().min(remaining)];
        read += slice.len();
        if let Some(found) = scan.push(slice) {
            return Ok(Some(found));
        }
        if hit_limit {
            return Ok(None);
        }
    }
    Ok(scan.finish())
}

/// Sliding overlap buffer for finding the player script URL across chunk boundaries.
#[derive(Default)]
struct ScriptUrlScan {
    window: Vec<u8>,
}

impl ScriptUrlScan {
    fn push(&mut self, chunk: &[u8]) -> Option<Url> {
        self.window.extend_from_slice(chunk);
        if let Some(found) = script_url_in(&self.window, false) {
            return Some(found);
        }
        if self.window.len() > SCRIPT_URL_OVERLAP {
            let drop_n = self.window.len() - SCRIPT_URL_OVERLAP;
            self.window.drain(..drop_n);
        }
        None
    }

    fn finish(&self) -> Option<Url> {
        script_url_in(&self.window, true)
    }
}

/// Non-identifier terminators after `.js` so `.json`, `.jsx`, `.jsm` and `.js.map` are rejected.
fn is_script_url_terminator(byte: u8) -> bool {
    matches!(
        byte,
        b'"' | b'\'' | b'?' | b'#' | b'>' | b' ' | b'\t' | b'\n' | b'\r' | b'\\'
    )
}

fn script_url_in(html: &[u8], is_final: bool) -> Option<Url> {
    let prefix = SCRIPT_PREFIX.as_bytes();
    let mut rest = html;
    while let Some(at) = find(rest, prefix) {
        let after_prefix = rest.get(at + prefix.len()..)?;
        let name_len = after_prefix
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric())
            .count();
        let (name, after_name) = after_prefix.split_at_checked(name_len)?;
        if !name.is_empty()
            && let Some(trailing) = after_name.strip_prefix(b".js")
        {
            let terminated = trailing
                .first()
                .copied()
                .map_or(is_final, is_script_url_terminator);
            if terminated {
                let raw = std::str::from_utf8(name).ok()?;
                if let Ok(url) = Url::parse(&format!("{SCRIPT_PREFIX}{raw}.js")) {
                    return Some(url);
                }
            }
        }
        rest = after_name;
    }
    None
}

/// The web player's main script, as its page names it; its stylesheet of the
/// same name comes first.
#[cfg(test)]
fn script_url(html: &str) -> Option<Url> {
    script_url_in(html.as_bytes(), true)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    let Some((&first, rest)) = needle.split_first() else {
        return Some(0);
    };
    let end = haystack.len().checked_sub(needle.len())? + 1;
    let mut pos = 0;
    while pos < end {
        let rel = haystack[pos..end].iter().position(|&b| b == first)?;
        let start = pos + rel;
        if haystack[start + 1..start + needle.len()] == *rest {
            return Some(start);
        }
        pos = start + 1;
    }
    None
}

const SEARCH_MARKER: &[u8] = br#""searchSuggestions","query",""#;
const LIBRARY_MARKER: &[u8] = br#""libraryV3","query",""#;
const PLAYLIST_MARKER: &[u8] = br#""fetchPlaylistContents","query",""#;
const LIKED_MARKER: &[u8] = br#""fetchLibraryTracks","query",""#;

// Streams Spotify's player bundle in 32 KiB batches with a 2 KiB overlap tail.
async fn stream_script_config(
    response: reqwest::Response,
    limit: usize,
) -> Result<Option<Config>, Fail> {
    let mut scan = ScriptConfigScan::default();
    crate::http::each_chunk(response, limit, |chunk| {
        scan.push(chunk);
        Ok(())
    })
    .await
    .map_err(|e| Fail::Network(format!("Spotify's player script couldn't be reached: {e}")))?;
    Ok(scan.finish())
}

/// Sliding overlap scanner that keeps the newest secret key and query hashes across chunks.
#[derive(Default)]
struct ScriptConfigScan {
    window: Vec<u8>,
    best: Option<(u64, Vec<u8>)>,
    search: Option<String>,
    library: Option<String>,
    playlist: Option<String>,
    liked: Option<String>,
}

impl ScriptConfigScan {
    fn push(&mut self, chunk: &[u8]) {
        // Buffer incoming chunks up to 32 KiB so we scan once per batch and keep a 2 KiB tail.
        let mut rest = chunk;
        while !rest.is_empty() {
            let space = SCRIPT_BATCH.saturating_sub(self.window.len()).max(1);
            let take = rest.len().min(space);
            self.window.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            if self.window.len() >= SCRIPT_BATCH {
                self.scan(false);
                let drop_n = self.window.len() - SCRIPT_OVERLAP;
                self.window.drain(..drop_n);
            }
        }
    }

    fn finish(mut self) -> Option<Config> {
        self.scan(true);
        let (version, secret) = self.best?;
        Some(Config {
            version,
            secret: String::from_utf8_lossy(&secret).into_owned(),
            search: self.search?,
            script: String::new(),
            library: self.library,
            playlist: self.playlist,
            liked: self.liked,
            imports_sought: true,
        })
    }

    fn scan(&mut self, is_final: bool) {
        scan_secrets(&self.window, is_final, &mut self.best);
        if self.search.is_none() {
            self.search = query_hash(&self.window, SEARCH_MARKER);
        }
        if self.library.is_none() {
            self.library = query_hash(&self.window, LIBRARY_MARKER);
        }
        if self.playlist.is_none() {
            self.playlist = query_hash(&self.window, PLAYLIST_MARKER);
        }
        if self.liked.is_none() {
            self.liked = query_hash(&self.window, LIKED_MARKER);
        }
    }
}

#[cfg(test)]
fn config_in_script(script: &[u8]) -> Option<Config> {
    let mut scan = ScriptConfigScan::default();
    scan.push(script);
    scan.finish()
}

fn scan_secrets(script: &[u8], is_final: bool, best: &mut Option<(u64, Vec<u8>)>) {
    let mut rest = script;
    while let Some(at) = find(rest, b"secret:") {
        let Some(after_key) = rest.get(at + b"secret:".len()..) else {
            break;
        };
        rest = after_key;
        // Most are a variable's name, not a literal.
        let Some(&quote) = rest
            .first()
            .filter(|&&quote| quote == b'\'' || quote == b'"')
        else {
            continue;
        };
        let mut secret = Vec::new();
        let mut end = None;
        let mut bytes = rest.iter().enumerate().skip(1);
        while let Some((i, &byte)) = bytes.next() {
            if byte == quote {
                end = Some(i);
                break;
            }
            if i > MAX_SECRET_BYTES || byte == b'\r' || byte == b'\n' {
                break;
            }
            // An escaped character is taken as it is.
            let byte = match byte {
                b'\\' => match bytes.next() {
                    Some((esc_i, &escaped))
                        if esc_i <= MAX_SECRET_BYTES && escaped != b'\r' && escaped != b'\n' =>
                    {
                        escaped
                    }
                    _ => break,
                },
                byte => byte,
            };
            secret.push(byte);
        }
        let Some(end) = end else {
            // Skip past a stray quote or oversize literal and keep scanning the buffer.
            rest = rest.get(1..).unwrap_or_default();
            continue;
        };
        let Some(after) = rest
            .get(end + 1..)
            .and_then(|tail| tail.strip_prefix(b",version:".as_slice()))
        else {
            rest = rest.get(1..).unwrap_or_default();
            continue;
        };
        let digits = after
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        // Wait for a non-digit terminator unless finished so version digits aren't split.
        if digits == 0 || (!is_final && digits == after.len()) {
            rest = rest.get(1..).unwrap_or_default();
            continue;
        }
        rest = &after[digits..];
        let version = std::str::from_utf8(&after[..digits])
            .ok()
            .and_then(|s| s.parse::<u64>().ok());
        if let Some(version) = version
            && best.as_ref().is_none_or(|(newest, _)| version > *newest)
        {
            *best = Some((version, secret));
        }
    }
}

/// A query's hash, only whole and lowercase.
fn query_hash(script: &[u8], marker: &[u8]) -> Option<String> {
    let mut rest = script;
    while let Some(at) = find(rest, marker) {
        let after = rest.get(at + marker.len()..)?;
        let hash = after.get(..65)?;
        let (&closing, hex) = hash.split_last()?;
        let lower_hex = |byte: &u8| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte);
        if closing == b'"' && hex.iter().all(lower_hex) {
            return Some(String::from_utf8_lossy(hex).into_owned());
        }
        rest = after;
    }
    None
}

/// As the web player derives it: each character's code XOR a rolling 9 to
/// 41, written out in decimal.
fn key_from_secret(secret: &str) -> Vec<u8> {
    secret
        .encode_utf16()
        .enumerate()
        .map(|(i, unit)| (unit ^ (i % 33 + 9) as u16).to_string())
        .collect::<String>()
        .into_bytes()
}

/// RFC 2104, as nothing else in the app needs an HMAC crate.
fn hmac_sha1(key: &[u8], message: &[u8]) -> [u8; 20] {
    let mut block = [0u8; 64];
    if key.len() > block.len() {
        block[..20].copy_from_slice(&Sha1::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let inner = Sha1::new()
        .chain_update(block.map(|byte| byte ^ 0x36))
        .chain_update(message)
        .finalize();
    Sha1::new()
        .chain_update(block.map(|byte| byte ^ 0x5c))
        .chain_update(inner)
        .finalize()
        .into()
}

/// RFC 6238 with SHA-1, 30 s steps and six digits.
fn totp(key: &[u8], unix_secs: u64) -> String {
    let mac = hmac_sha1(key, &(unix_secs / 30).to_be_bytes());
    // SHA-1 is 20 bytes, so the offset's four bytes are always within.
    let offset = usize::from(mac[19] & 0x0f);
    let code = u32::from_be_bytes([
        mac[offset],
        mac[offset + 1],
        mac[offset + 2],
        mac[offset + 3],
    ]) & 0x7fff_ffff;
    format!("{:06}", code % 1_000_000)
}

/// `EntityCanvazRequest`: an `Entity { entity_uri = 1 }` in field 1 for each
/// track.
fn canvas_request(uris: &[String]) -> Vec<u8> {
    let (mut request, mut entity) = (Vec::new(), Vec::new());
    for uri in uris {
        entity.clear();
        proto::push_bytes_field(&mut entity, 1, uri.as_bytes());
        proto::push_bytes_field(&mut request, 1, &entity);
    }
    request
}

/// `EntityCanvazResponse`'s looping videos by track; None when it isn't
/// protobuf. Spotify's 9:16 stills are passed over.
fn canvases(response: &[u8]) -> Option<HashMap<String, Url>> {
    let mut found = HashMap::new();
    for (number, value) in proto::parse_fields(response)? {
        let (1, proto::Value::Bytes(canvas)) = (number, value) else {
            continue;
        };
        let (mut video, mut uri, mut kind) = (None, None, 0);
        for field in proto::parse_fields(canvas)? {
            match field {
                (2, proto::Value::Bytes(bytes)) => {
                    video = Url::parse(&String::from_utf8_lossy(bytes)).ok();
                }
                (4, proto::Value::Varint(value)) => kind = value,
                (5, proto::Value::Bytes(bytes)) => {
                    uri = Some(String::from_utf8_lossy(bytes).into_owned());
                }
                _ => {}
            }
        }
        // 1 to 3 are videos; 0 is a still image and 4 a GIF.
        if let (Some(uri), Some(video)) = (uri, video)
            && (1..=3).contains(&kind)
            && video.path().ends_with(".mp4")
            && motion_allowed(&video)
        {
            found.entry(uri).or_insert(video);
        }
    }
    Some(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_only_playlist_links() {
        const ID: &str = "37i9dQZF1DXcBWIGoYBM5M";
        let uri = |link: &str| Some(SpotifyPlaylist::from_link(link, String::new())?.uri);
        for good in [
            format!("https://open.spotify.com/playlist/{ID}"),
            format!("https://open.spotify.com/playlist/{ID}?si=a1b2c3d4e5f6"),
            format!("https://open.spotify.com/intl-de/playlist/{ID}?si=x"),
            format!("spotify:playlist:{ID}"),
            format!("  \n https://open.spotify.com/playlist/{ID}\t "),
        ] {
            assert_eq!(uri(&good), Some(format!("spotify:playlist:{ID}")), "{good}");
        }
        let short = &ID[..21];
        for bad in [
            format!("https://open.spotify.com/album/{ID}"),
            format!("https://open.spotify.com/track/{ID}"),
            format!("https://open.spotify.com/playlist/{short}"),
            format!("https://open.spotify.com/playlist/{ID}A"),
            format!("spotify:playlist:{short}"),
            format!("https://example.com/playlist/{ID}"),
            format!("https://open.spotify.com.example.com/playlist/{ID}"),
            format!("http://open.spotify.com/playlist/{ID}"),
            "https://spotify.link/AbCdEfGhIjK".into(),
            format!("spotify:album:{ID}"),
            "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5-".into(),
            String::new(),
        ] {
            assert_eq!(uri(&bad), None, "{bad}");
        }
        assert_eq!(
            SpotifyPlaylist::from_link(&format!("spotify:playlist:{ID}"), "Shared".into()),
            Some(SpotifyPlaylist {
                uri: format!("spotify:playlist:{ID}"),
                name: "Shared".into(),
                count: None,
            })
        );
    }

    // Codes

    #[test]
    fn hmac_meets_rfc_2202() {
        let hex = |mac: [u8; 20]| mac.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let long = "Test Using Larger Than Block-Size Key";
        let first = format!("{long} - Hash Key First");
        let both = format!("{long} and Larger Than One Block-Size Data");
        let cases: [(&[u8], &[u8], &str); 4] = [
            (
                &[0x0b; 20],
                b"Hi There",
                "b617318655057264e28bc0b6fb378c8ef146be00",
            ),
            (
                b"Jefe",
                b"what do ya want for nothing?",
                "effcdf6ae5eb2fa2d27416d5f184df9c259a7c79",
            ),
            // Keys past a block are hashed first, as Spotify's derived ones are.
            (
                &[0xaa; 80],
                first.as_bytes(),
                "aa4ae5e15272d00e95705637ce8a3b55ed402112",
            ),
            (
                &[0xaa; 80],
                both.as_bytes(),
                "e8e99d0f45237d786d6bbaa7965c7808bbff1a91",
            ),
        ];
        for (key, message, mac) in cases {
            assert_eq!(hex(hmac_sha1(key, message)), mac);
        }
    }

    #[test]
    fn makes_rfc_6238s_sha1_codes() {
        let key = b"12345678901234567890";
        assert_eq!(totp(key, 59), "287082");
        // Zero-padded.
        assert_eq!(totp(key, 1_111_111_109), "081804");
    }

    #[test]
    fn derives_the_key_as_the_web_player_does() {
        // 65 ^ 9, 122 ^ 10, 33 ^ 11.
        assert_eq!(key_from_secret("Az!"), b"7211242");
        // The XOR rolls over after 33 characters.
        let long = String::from_utf8(key_from_secret(&"a".repeat(34))).unwrap();
        assert!(long.starts_with("104") && long.ends_with("72104"));
    }

    // Script

    fn hash() -> String {
        "0123456789abcdef".repeat(4)
    }

    #[test]
    fn reads_the_newest_key_and_the_search_hash_from_the_script() {
        let hash = hash();
        let script = format!(
            r#"x.generate({{secret:e,algorithm:t}});let ej=[{{secret:'q\'w',version:12}},{{secret:"a\\b\"c",version:15}},
            {{secret:'old',version:9}}].map(e=>e);let hJ=new hz.l("searchSuggestions","query","{hash}",null);"#
        );
        let expected = Config {
            version: 15,
            secret: r#"a\b"c"#.into(),
            search: hash.clone(),
            imports_sought: true,
            ..Config::default()
        };
        assert_eq!(config_in_script(script.as_bytes()), Some(expected));
        let single =
            format!(r#"{{secret:'q\'w\\',version:3}};("searchSuggestions","query","{hash}""#);
        assert_eq!(config_in_script(single.as_bytes()).unwrap().secret, r"q'w\");
    }

    #[test]
    fn wants_a_key_and_a_whole_lowercase_hash() {
        let hash = hash();
        let script = |key: &str, hash: &str| {
            format!(r#"{{secret:{key},version:3}};("searchSuggestions","query","{hash}""#)
        };
        assert_eq!(config_in_script(script("e", &hash).as_bytes()), None);
        assert_eq!(
            config_in_script(script("'k'", &hash.to_uppercase()).as_bytes()),
            None
        );
        assert_eq!(
            config_in_script(script("'k'", &hash[..63]).as_bytes()),
            None
        );
        assert_eq!(config_in_script(b"{secret:'unterminated"), None);
    }

    #[test]
    fn streams_script_config_across_chunk_and_window_boundaries() {
        let (search, lib, pl, liked) = (
            hash(),
            "1111222233334444".repeat(4),
            "5555666677778888".repeat(4),
            "9999aaaabbbbcccc".repeat(4),
        );
        let small = format!(
            r#"let a=[{{secret:'q\'w',version:12}},{{secret:"a\\b\"c",version:15}}];("searchSuggestions","query","{search}");("libraryV3","query","{lib}");("fetchPlaylistContents","query","{pl}");("fetchLibraryTracks","query","{liked}");"#
        );
        let expected = Config {
            version: 15,
            secret: r#"a\b"c"#.into(),
            search: search.clone(),
            script: String::new(),
            library: Some(lib.clone()),
            playlist: Some(pl.clone()),
            liked: Some(liked.clone()),
            imports_sought: true,
        };
        for chunk_size in [1, 2, 3, 7, 19, 64, small.len()] {
            let mut scan = ScriptConfigScan::default();
            for chunk in small.as_bytes().chunks(chunk_size) {
                scan.push(chunk);
            }
            assert_eq!(scan.finish(), Some(expected.clone()), "chunk {chunk_size}");
        }
        // Pad past 32 KiB so secrets and hashes cross batch drains while the window stays bounded.
        let pad = "x".repeat(SCRIPT_BATCH + 17);
        let big = format!(
            r#"{pad}{{secret:'old',version:9}}{pad}("searchSuggestions","query","{search}"){pad}{{secret:'newest',version:42}}{pad}("libraryV3","query","{lib}")"#
        );
        let mut scan = ScriptConfigScan::default();
        for chunk in big.as_bytes().chunks(4096) {
            scan.push(chunk);
            assert!(scan.window.len() < SCRIPT_BATCH);
        }
        let got = scan.finish().unwrap();
        assert_eq!(got.version, 42);
        assert_eq!(got.secret, "newest");
        assert_eq!(got.search, search);
        assert_eq!(got.library.as_deref(), Some(lib.as_str()));
        assert_eq!(got.playlist, None);
        assert_eq!(got.liked, None);

        // Version digits landing right at EOF still parse on finish.
        let eof_version =
            format!(r#"("searchSuggestions","query","{search}");{{secret:'k',version:42"#);
        let mut scan = ScriptConfigScan::default();
        for chunk in eof_version.as_bytes().chunks(1) {
            scan.push(chunk);
        }
        let got = scan.finish().unwrap();
        assert_eq!(got.version, 42);
        assert_eq!(got.secret, "k");

        // Stray unterminated, newline-broken, and oversized secret quotes never hide real keys.
        let long_junk = "a".repeat(MAX_SECRET_BYTES + 40);
        let noisy = format!(
            r#"{{secret:'stray {long_junk} {{secret:"broken
{{secret:'also stray {{secret:'real',version:77}};("searchSuggestions","query","{search}")"#
        );
        let got = config_in_script(noisy.as_bytes()).unwrap();
        assert_eq!(got.version, 77);
        assert_eq!(got.secret, "real");
    }

    #[test]
    fn finds_the_main_script_in_the_page() {
        let page = r#"
            <link href="https://open.spotifycdn.com/cdn/build/web-player/web-player.9f8e7d6c.css"/>
            <script src="https://open.spotifycdn.com/cdn/build/web-player/web-player.1a2b3c4d.js"></script>
            "#;
        assert_eq!(
            script_url(page).unwrap().as_str(),
            "https://open.spotifycdn.com/cdn/build/web-player/web-player.1a2b3c4d.js"
        );
        assert_eq!(script_url("web-player.1a2b.css"), None);
    }

    #[test]
    fn chunked_script_url_scan_across_boundaries_rejects_json_jsx_map() {
        let page = concat!(
            r#"<link href="https://open.spotifycdn.com/cdn/build/web-player/web-player.aaa1.css"/>"#,
            r#"<link href="https://open.spotifycdn.com/cdn/build/web-player/web-player.bbb2.json"/>"#,
            r#"<link href="https://open.spotifycdn.com/cdn/build/web-player/web-player.ccc3.jsx"/>"#,
            r#"<link href="https://open.spotifycdn.com/cdn/build/web-player/web-player.ddd4.jsm"/>"#,
            r#"<link href="https://open.spotifycdn.com/cdn/build/web-player/web-player.eee5.js.map"/>"#,
            r#"<script src="https://open.spotifycdn.com/cdn/build/web-player/web-player.1a2b3c4d.js"></script>"#,
        );
        let want = "https://open.spotifycdn.com/cdn/build/web-player/web-player.1a2b3c4d.js";
        for chunk_size in [1, 2, 3, 7, 19, 64, 128, page.len()] {
            let mut scan = ScriptUrlScan::default();
            let found = page
                .as_bytes()
                .chunks(chunk_size)
                .find_map(|c| scan.push(c))
                .or_else(|| scan.finish());
            assert_eq!(
                found.as_ref().map(Url::as_str),
                Some(want),
                "chunk size {chunk_size}"
            );
        }
        let map_only = r#"<script src="https://open.spotifycdn.com/cdn/build/web-player/web-player.eee5.js.map"></script>"#;
        let mut scan = ScriptUrlScan::default();
        assert_eq!(
            map_only
                .as_bytes()
                .chunks(3)
                .find_map(|c| scan.push(c))
                .or_else(|| scan.finish()),
            None
        );
    }

    #[test]
    fn network_backoff_skips_429_and_tracks_server_errors() {
        assert!(!should_back_off_network_with(
            &Fail::Status(429, "s"),
            false,
            false
        ));
        assert!(!should_back_off_network_with(
            &Fail::Status(503, "s"),
            false,
            false
        ));
        assert!(should_back_off_network_with(
            &Fail::Status(500, "s"),
            false,
            false
        ));
        assert!(should_back_off_network_with(
            &Fail::Network("reset".into()),
            false,
            false
        ));
        assert!(!should_back_off_network_with(
            &Fail::Network("offline".into()),
            true,
            false
        ));
        assert!(!should_back_off_network_with(
            &Fail::Network("held".into()),
            false,
            true
        ));
        assert!(!should_back_off_network_with(
            &Fail::Parse("bad"),
            false,
            false
        ));
    }

    #[test]
    fn reuses_the_last_runs_config() {
        let file = std::env::temp_dir().join(format!("lily-spotify-{}.json", std::process::id()));
        let saved = Config {
            version: 7,
            secret: "k".into(),
            search: hash(),
            script: "https://open.spotifycdn.com/cdn/build/web-player/web-player.1a.js".into(),
            ..Config::default()
        };
        crate::settings::write_atomic(&file, &serde_json::to_vec(&saved).unwrap()).unwrap();
        let spotify = Spotify::new(file.clone());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        // No proxy or timeouts, so a request would fail rather than be needed.
        let config = runtime.block_on(spotify.config(&reqwest::Client::new(), None, true));
        let _ = std::fs::remove_file(&file);
        assert!(matches!(config, Ok(Some(config)) if config == saved));
    }

    // Protobuf

    #[test]
    fn encodes_the_canvas_request() {
        let uri = "spotify:track:a";
        let mut expected = vec![0x0A, 17, 0x0A, 15];
        expected.extend_from_slice(uri.as_bytes());
        assert_eq!(canvas_request(&[uri.into()]), expected);
        // Lengths past 127 take two bytes.
        assert_eq!(field(1, &[0; 200])[..3], [0x0A, 0xC8, 0x01]);
    }

    fn field(number: u8, value: &[u8]) -> Vec<u8> {
        let mut data = Vec::new();
        proto::push_bytes_field(&mut data, number.into(), value);
        data
    }

    fn varint_field(number: u8, value: u8) -> Vec<u8> {
        vec![number << 3, value]
    }

    fn text(number: u8, value: &str) -> Vec<u8> {
        field(number, value.as_bytes())
    }

    fn canvas(uri: &str, kind: u8, url: &str, still: Option<&str>) -> Vec<u8> {
        // A fixed64 and a fixed32 field the reader must step over.
        let mut body = text(1, "id");
        body.extend([3 << 3 | 1, 7, 7, 7, 7, 7, 7, 7, 7, 10 << 3 | 5, 1, 2, 3, 4]);
        body.extend(text(2, url));
        body.extend(varint_field(4, kind));
        body.extend(text(5, uri));
        // A `Thumbnail`, which the reader steps over.
        if let Some(still) = still {
            let thumbnail = [varint_field(1, 120), varint_field(2, 60), text(3, still)].concat();
            body.extend(field(13, &thumbnail));
        }
        field(1, &body)
    }

    fn response() -> Vec<u8> {
        let canvaz = |name: &str| format!("https://canvaz.scdn.co/upload/{name}");
        [
            canvas("spotify:track:image", 0, &canvaz("a.jpg"), None),
            canvas(
                "spotify:track:song",
                3,
                &canvaz("b.cnvs.mp4"),
                Some("https://i.scdn.co/image/large"),
            ),
            canvas("spotify:track:other", 1, &canvaz("c.cnvs.mp4"), None),
            canvas(
                "spotify:track:foreign",
                2,
                "https://example.com/upload/d.cnvs.mp4",
                None,
            ),
            varint_field(2, 60),
        ]
        .concat()
    }

    #[test]
    fn reads_looping_videos_by_track_without_spotifys_stills() {
        let found = canvases(&response()).unwrap();
        // An image and a foreign host are passed over.
        let mut tracks: Vec<_> = found.keys().map(String::as_str).collect();
        tracks.sort_unstable();
        assert_eq!(tracks, ["spotify:track:other", "spotify:track:song"]);
        let song = found.get("spotify:track:song").map(Url::as_str);
        assert_eq!(song, Some("https://canvaz.scdn.co/upload/b.cnvs.mp4"));
    }

    #[test]
    fn reads_hostile_bytes_as_malformed_without_panicking() {
        let whole = response();
        for end in 0..whole.len() {
            let _ = canvases(&whole[..end]);
        }
        // A length past the end.
        assert_eq!(canvases(&[0x0A, 0x05, 0x01]), None);
        // A huge length.
        assert_eq!(
            canvases(&[[0x0A].as_slice(), &[0xFF; 9], &[0x01]].concat()),
            None
        );
        // A varint past ten bytes.
        assert_eq!(canvases(&[[0x08].as_slice(), &[0x80; 11]].concat()), None);
        // Groups aren't read.
        assert_eq!(canvases(&[0x0B, 0x0C]), None);
        // xorshift, as nothing else needs a random crate.
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..500 {
            let length = next() % 64;
            let bytes: Vec<u8> = (0..length).map(|_| next() as u8).collect();
            let _ = canvases(&bytes);
        }
    }

    // Search and match

    #[test]
    fn reads_the_tracks_among_the_top_results() {
        let answer = r#"
            {"data":{"searchV2":{"topResultsV2":{"itemsV2":[
            {"item":{"data":{"__typename":"Album","uri":"spotify:album:x","name":"Song"}}},
            {"item":{"data":{"__typename":"Track","uri":"spotify:track:1","name":"Song",
              "artists":{"items":[{"profile":{"name":"The Band"}}]},"albumOfTrack":{"name":"Hits"},
              "duration":{"totalMilliseconds":201800}}}}]}}}}
            "#;
        let found = candidates(&serde_json::from_str(answer).unwrap()).unwrap();
        let [track] = found.as_slice() else {
            panic!("{} tracks", found.len());
        };
        assert_eq!(track.id, "spotify:track:1");
        assert_eq!(track.artists, ["The Band"]);
        assert_eq!(track.album.as_deref(), Some("Hits"));
        assert_eq!(track.seconds, Some(201.8));
        // Another shape isn't none.
        assert!(candidates(&serde_json::from_str(r#"{"data":{}}"#).unwrap()).is_none());
    }

    #[test]
    fn takes_only_a_cookie_fit_for_a_header() {
        assert_eq!(
            cookie_value("  sp_dc=AQBx-y_z9  \n").as_deref(),
            Some("AQBx-y_z9")
        );
        assert_eq!(cookie_value("AQBx").as_deref(), Some("AQBx"));
        for bad in ["", "sp_dc=", "a b", "a;b", "a,b", "a\r\nX-Evil: 1", "é"] {
            assert_eq!(cookie_value(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn its_futures_can_run_on_the_runtime() {
        fn send<T: Send>(_: T) {}
        let spotify = Spotify::new(PathBuf::new());
        let client = reqwest::Client::new();
        send(spotify.canvas(&client, "", "", &[], None, None));
        send(spotify.check(&client, ""));
        send(spotify.playlists(&client, ""));
        send(spotify.rows(&client, "", ""));
    }

    #[test]
    fn find_matches_first_byte_skip_scan_edge_cases() {
        assert_eq!(find(b"abc", b""), Some(0));
        assert_eq!(find(b"", b"a"), None);
        assert_eq!(find(b"a", b"ab"), None);
        assert_eq!(find(b"a", b"a"), Some(0));
        assert_eq!(find(b"a", b"b"), None);
        assert_eq!(find(b"aab", b"ab"), Some(1));
        assert_eq!(find(b"secret:x,secret:'k'", b"secret:'"), Some(9));
        assert_eq!(find(b"abc", b"abd"), None);
    }

    #[tokio::test]
    async fn canvas_short_circuits_symbol_only_title_or_artist() {
        let client = reqwest::Client::new();
        let spotify = Spotify::new(PathBuf::from("unused"));
        let artist = vec!["Artist".to_owned()];
        let symbol_artist = vec!["!!!".to_owned()];
        assert!(
            matches!(
                spotify
                    .canvas(&client, "cookie", "!!!", &artist, None, None)
                    .await,
                Ok(None)
            ),
            "symbol-only title short-circuits before auth or search"
        );
        assert!(
            matches!(
                spotify
                    .canvas(&client, "cookie", "Song", &symbol_artist, None, None)
                    .await,
                Ok(None)
            ),
            "symbol-only artist short-circuits before auth or search"
        );
    }

    // Import

    #[test]
    fn reads_imports_hashes_where_the_script_has_them() {
        let (search, other) = (hash(), "fedcba9876543210".repeat(4));
        let script = format!(
            r#"{{secret:'k',version:3}};a=new x.l("searchSuggestions","query","{search}",null),
            b=new x.l("libraryV3","query","{other}",null),c=new x.l("fetchPlaylistContents","query","{other}",null);"#
        );
        let config = config_in_script(script.as_bytes()).unwrap();
        assert_eq!(config.search, search);
        assert_eq!(config.library.as_deref(), Some(other.as_str()));
        assert_eq!(config.playlist.as_deref(), Some(other.as_str()));
        assert_eq!(config.liked, None, "one missing costs Canvas nothing");
        assert!(config.imports_sought);

        let kept = format!(r#"{{"version":3,"secret":"k","search":"{search}"}}"#);
        let kept: Config = serde_json::from_str(&kept).unwrap();
        assert_eq!(kept.library, None, "a config kept from before import reads");
        assert!(!kept.imports_sought, "so its script is read again");
    }

    fn json(text: &str) -> Value {
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn reads_the_playlists_and_liked_songs_passing_over_folders() {
        let answer = json(
            r#"{"data":{"me":{"libraryV3":{"totalCount":5,"items":[
            {"item":{"data":{"__typename":"PseudoPlaylist","uri":"spotify:collection:tracks","name":"Liked Songs","count":321}}},
            {"item":{"data":{"__typename":"Folder","uri":"spotify:user:me:folder:1","name":"Old"}}},
            {"item":{"data":{"__typename":"Playlist","uri":"spotify:playlist:a","name":"Road trip"}}},
            {"item":{"data":{"__typename":"PseudoPlaylist","uri":"spotify:collection:your-episodes","name":"Your Episodes"}}},
            {"item":{"data":{"__typename":"NotFound"}}}
            ]}}}}"#,
        );
        let page = library(&answer).unwrap();
        let playlist = |uri: &str, name: &str, count| SpotifyPlaylist {
            uri: uri.into(),
            name: name.into(),
            count,
        };
        assert_eq!(
            page.items,
            [
                playlist(LIKED, "Liked Songs", Some(321)),
                playlist("spotify:playlist:a", "Road trip", None),
            ]
        );
        assert_eq!((page.read, page.total), (5, 5));
        assert!(
            library(&json(r#"{"data":{"me":null}}"#)).is_none(),
            "signed out isn't empty"
        );
    }

    #[test]
    fn reads_a_playlists_songs_passing_over_what_is_no_song() {
        let answer = json(
            r#"{"data":{"playlistV2":{"content":{"totalCount":6,"items":[
            {"itemV2":{"data":{"__typename":"Track","name":"Get Lucky (feat. Pharrell Williams)",
              "albumOfTrack":{"name":"Random Access Memories"},
              "artists":{"items":[{"profile":{"name":"Daft Punk"}},{"profile":{"name":"Pharrell Williams"}}]},
              "trackDuration":{"totalMilliseconds":369626}}}},
            {"itemV2":{"data":{"__typename":"LocalTrack","name":"Demo","artistName":"Me"}}},
            {"itemV2":{"data":{"__typename":"NotFound"}}},
            {"itemV2":{"data":{"__typename":"Episode","name":"Show"}}},
            {"itemV2":{"data":{"__typename":"Track","name":"Nobody's","artists":{"items":[]}}}},
            {"itemV2":null}
            ]}}}}"#,
        );
        let config = Config {
            playlist: Some(hash()),
            ..Config::default()
        };
        let query = TrackQuery::new("spotify:playlist:a", &config);
        assert_eq!(query.operation, "fetchPlaylistContents");
        assert_eq!(query.hash, Some(hash().as_str()));
        let page = query.tracks(&answer).unwrap();
        let [song] = page.items.as_slice() else {
            panic!("{} songs", page.items.len());
        };
        assert_eq!(song.artist, "Daft Punk, Pharrell Williams");
        assert_eq!(song.album, "Random Access Memories");
        assert_eq!(song.duration, Some(369.626));
        assert_eq!((page.read, page.total), (6, 6), "every entry counts");
    }

    #[test]
    fn reads_liked_songs_by_their_own_length() {
        let answer = json(
            r#"{"data":{"me":{"library":{"tracks":{"totalCount":1,"items":[
            {"track":{"data":{"__typename":"Track","name":"Song","artists":{"items":[{"profile":{"name":"Band"}}]},
              "albumOfTrack":{"name":"Record"},"duration":{"totalMilliseconds":225000}}}}]}}}}}"#,
        );
        let config = Config::default();
        let liked = TrackQuery::new(LIKED, &config);
        assert_eq!(liked.operation, "fetchLibraryTracks");
        assert_eq!(
            liked.tracks(&answer).unwrap().items[0].duration,
            Some(225.0)
        );
        let playlist = TrackQuery::new("spotify:playlist:a", &config);
        assert!(
            playlist.tracks(&answer).is_none(),
            "read only as its own kind"
        );
        let uncounted = json(r#"{"data":{"me":{"library":{"tracks":{"items":[]}}}}}"#);
        assert!(
            liked.tracks(&uncounted).is_none(),
            "without a count it could end early"
        );
    }

    /// What was read, and the offsets asked.
    type Paged = (Result<(Vec<usize>, bool), String>, Vec<usize>);

    fn paged(cap: usize, answer: impl Fn(usize) -> Page<usize>) -> Paged {
        let asked = std::cell::RefCell::new(Vec::new());
        let read = pages(cap, TRACK_PAGE, "stalled", |offset| {
            asked.borrow_mut().push(offset);
            std::future::ready(Ok(answer(offset)))
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let read = runtime.block_on(read).map_err(|f| f.sentence());
        (read, asked.into_inner())
    }

    #[test]
    fn pages_until_the_count_or_the_cap() {
        let hundreds = |offset: usize| Page {
            items: (offset..offset + 100).collect(),
            read: 100,
            total: 1000,
        };
        let (read, asked) = paged(250, hundreds);
        assert_eq!(asked, [0, 100, 200], "stops once past the cap");
        assert_eq!(read.unwrap(), ((0..250).collect(), true));

        let sparse = |offset: usize| Page {
            items: vec![offset],
            read: 100,
            total: 250,
        };
        let (read, asked) = paged(3, sparse);
        assert_eq!(asked, [0, 100, 200], "the cap counts items kept");
        assert_eq!(read.unwrap(), (vec![0, 100, 200], false));

        let exact = |_| Page {
            items: vec![1, 2],
            read: 2,
            total: 2,
        };
        assert_eq!(paged(2, exact).0.unwrap(), (vec![1, 2], false));
        let empty = |_| Page {
            items: Vec::new(),
            read: 0,
            total: 0,
        };
        assert_eq!(paged(9, empty).0.unwrap(), (Vec::new(), false));
    }

    #[test]
    fn fails_on_an_empty_page_short_of_the_count() {
        let stalls = |offset: usize| Page {
            items: if offset == 0 { vec![1, 2] } else { Vec::new() },
            read: if offset == 0 { 30 } else { 0 },
            total: 1000,
        };
        let (read, asked) = paged(usize::MAX, stalls);
        assert_eq!(asked, [0, 30], "a short page isn't taken for a full one");
        assert_eq!(read.unwrap_err(), "stalled");
    }

    #[tokio::test]
    async fn pages_fetches_four_way_waves_and_falls_back_on_short_page() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // 550 items across 6 pages: page 0, then 4-way wave [100..=400], then [500].
        let active = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let (items, cut) = pages(1000, 100, "stalled", |offset| {
            let active = &active;
            let peak = &peak;
            async move {
                let now = active.fetch_add(1, Ordering::Relaxed) + 1;
                peak.fetch_max(now, Ordering::Relaxed);
                tokio::task::yield_now().await;
                active.fetch_sub(1, Ordering::Relaxed);
                let count = 550usize.saturating_sub(offset).min(100);
                Ok(Page {
                    items: (offset..offset + count).collect(),
                    read: count,
                    total: 550,
                })
            }
        })
        .await
        .unwrap_or_else(|f| panic!("{}", f.sentence()));
        assert!(!cut);
        assert_eq!(items, (0..550).collect::<Vec<_>>());
        assert_eq!(peak.load(Ordering::Relaxed), PAGE_WIDTH);

        // A short page mid-wave discards speculative pages after it and resumes sequentially.
        let asked = std::cell::RefCell::new(Vec::new());
        let (items, cut) = pages(1000, 100, "stalled", |offset| {
            asked.borrow_mut().push(offset);
            let count = match offset {
                200 => 40,
                o => 320usize.saturating_sub(o).min(100),
            };
            std::future::ready(Ok(Page {
                items: (offset..offset + count).collect(),
                read: count,
                total: 320,
            }))
        })
        .await
        .unwrap_or_else(|f| panic!("{}", f.sentence()));
        assert_eq!(asked.into_inner(), [0, 100, 200, 300, 240]);
        assert!(!cut);
        assert_eq!(items, (0..320).collect::<Vec<_>>());
    }

    // Live

    /// Without an account: the config, an anonymous token (which proves the
    /// codes and the key), and the search and Canvas with it. Canvas answers
    /// an anonymous token with none at all, hence the cookie.
    #[tokio::test]
    #[ignore]
    async fn live_reads_the_web_player_anonymously() {
        let client = crate::http::motion_client();
        let file = std::env::temp_dir().join("lily-spotify-live-anonymous.json");
        let _ = std::fs::remove_file(&file);
        let config = Spotify::new(file.clone())
            .scrape(client)
            .await
            .unwrap_or_else(|f| panic!("{}", f.sentence()));
        let (version, length) = (config.version, config.secret.len());
        println!(
            "config: version {version}, {length}-character secret, search {}",
            config.search
        );
        let wrong = Config {
            secret: format!("{}x", config.secret),
            ..config.clone()
        };
        let answered = |result: Result<Token, Fail>| match result {
            Ok(_) => "a token".to_owned(),
            Err(fail) => fail.sentence(),
        };
        println!(
            "a wrong code: {}",
            answered(token(client, None, &wrong).await)
        );
        println!(
            "a junk sp_dc: {}",
            answered(token(client, Some("junk"), &config).await)
        );
        // The saved config's script is still the page's, so this re-reads
        // only the page.
        let written = || std::fs::metadata(&file).and_then(|m| m.modified()).ok();
        let before = written().expect("the config wasn't saved");
        let checked = Spotify::new(file.clone()).check(client, "junk").await;
        assert_eq!(written(), Some(before), "the script was downloaded again");
        let _ = std::fs::remove_file(&file);
        assert!(
            matches!(checked, Err(CanvasError::SignedOut)),
            "{checked:?}"
        );
        let token = token(client, None, &config)
            .await
            .unwrap_or_else(|f| panic!("{}", f.sentence()));
        let left = token
            .expires
            .duration_since(SystemTime::now())
            .unwrap_or_default();
        println!("no cookie: a token, {} s left", left.as_secs());
        let session = Session { config, token };
        let uris = match search(client, "Snooze SZA", &session).await {
            Ok(found) => {
                for c in &found {
                    println!(
                        "  {} {:?} {:?} {:?} {:?}",
                        c.id, c.name, c.artists, c.album, c.seconds
                    );
                }
                sure(&found, "Snooze", "SZA", Some("SOS"), Some(202))
            }
            Err(fail) => {
                println!("search: {}", fail.sentence());
                Vec::new()
            }
        };
        println!("matches: {uris:?}");
        // Snooze's own, so Canvas is asked whatever the search answered.
        let uris = match uris.is_empty() {
            true => vec!["spotify:track:4iZ4pt7kvcaH6Yo8UoZ4s2".to_owned()],
            false => uris,
        };
        match canvas_for(client, &uris, &session.token.bearer).await {
            Ok(Some(url)) => save(client, url).await,
            Ok(None) => println!("Canvas: none for {uris:?}"),
            Err(fail) => println!("Canvas: {}", fail.sentence()),
        }
    }

    /// The whole path with the cookie in `LILY_SP_DC`, skipped without one.
    #[tokio::test]
    #[ignore]
    async fn live_finds_snoozes_canvas() {
        let Some(cookie) = std::env::var("LILY_SP_DC")
            .ok()
            .as_deref()
            .and_then(cookie_value)
        else {
            return println!("skipped: no LILY_SP_DC");
        };
        let client = crate::http::motion_client();
        let file = std::env::temp_dir().join("lily-spotify-live.json");
        let spotify = Spotify::new(file.clone());
        let checked = spotify.check(client, &cookie).await;
        assert!(checked.is_ok(), "{checked:?}");
        let artists = ["SZA".to_owned()];
        let found = spotify
            .canvas(client, &cookie, "Snooze", &artists, Some("SOS"), Some(202))
            .await;
        let _ = std::fs::remove_file(&file);
        match found {
            Ok(Some(url)) => save(client, url).await,
            other => panic!("Snooze: {other:?}"),
        }
    }

    /// Into the temporary folder, saying only its host and size.
    async fn save(client: &reqwest::Client, url: Url) {
        println!("Canvas: on {:?}", url.host_str());
        let clip = fetch(client.get(url), "the clip", 64 << 20).await;
        let clip = clip.unwrap_or_else(|f| panic!("{}", f.sentence()));
        let dir = std::env::temp_dir().join("lily-motion-sample");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("canvas.mp4"), &clip).unwrap();
        println!("clip: {} bytes", clip.len());
    }
}
