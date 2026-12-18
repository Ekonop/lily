//! The sign-in: the cookie, the login and channel it asks as, and its renewals.

use std::{
    borrow::Cow,
    hash::{BuildHasher, BuildHasherDefault, DefaultHasher},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, UNIX_EPOCH},
};

use reqwest::header::{COOKIE, USER_AGENT};
use serde::{Deserialize, Serialize};

use super::Error;
use crate::{
    api::{Account, SignedInAccount},
    platform::secret,
    streams::premium::{WEB_USER_AGENT, authorization, sapisid, unix_secs},
};

const FILE: &str = "sign-in.bin";
/// Before 0.2.1, as `{"auth_cookie": Login}`.
const OLD_FILE: &str = "rustypipe_cache.bin";
/// Its time is when a single-login file was last renewed, before each login kept its own.
const LEGACY_RENEWED_FILE: &str = "sign-in-renewed";

/// Essential YouTube and Google auth/consent cookies; drops tracking and preference bloat.
const ESSENTIAL_COOKIES: &[&str] = &[
    "SID",
    "HSID",
    "SSID",
    "APISID",
    "SAPISID",
    "__Secure-1PSID",
    "__Secure-3PSID",
    "__Secure-1PAPISID",
    "__Secure-3PAPISID",
    "__Secure-1PSIDTS",
    "__Secure-3PSIDTS",
    "__Secure-1PSIDCC",
    "__Secure-3PSIDCC",
    "LOGIN_INFO",
    "SOCS",
    "CONSENT",
    "SIDCC",
];
/// Cookies used to derive `Authorization` hashes.
const SESSION_COOKIES: &[&str] = &["SAPISID", "__Secure-1PAPISID", "__Secure-3PAPISID"];
/// The only cookies a `Set-Cookie` deletion may remove, as none of them signs in.
const DELETABLE_COOKIES: &[&str] = &[
    "SIDCC",
    "__Secure-1PSIDCC",
    "__Secure-3PSIDCC",
    "SOCS",
    "CONSENT",
];

/// Strips non-essential cookies from a `Cookie` header while never emptying a valid session.
pub fn prune_cookies(cookie: &str) -> String {
    let kept: Vec<(&str, &str)> = cookie
        .split(';')
        .filter_map(|pair| pair.trim().split_once('='))
        .filter(|(name, _)| !name.is_empty() && ESSENTIAL_COOKIES.contains(name))
        .collect();
    if !kept.iter().any(|(name, _)| SESSION_COOKIES.contains(name)) {
        return cookie.to_owned();
    }
    kept.into_iter()
        .map(|(n, v)| format!("{n}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Digits only, as it goes straight into InnerTube's JSON bodies.
pub fn is_page_id(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::api) struct Login {
    pub cookie: String,
    /// A brand channel's page ID; `None` for the login's own channel.
    #[serde(
        default,
        alias = "channel_syncid",
        alias = "account_syncid",
        skip_serializing_if = "Option::is_none"
    )]
    pub page: Option<String>,
    /// Which of the browser's logins it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_index: Option<String>,
}

// Never prints the cookie.
impl std::fmt::Debug for Login {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Login")
            .field("page", &self.page)
            .field("session_index", &self.session_index)
            .finish_non_exhaustive()
    }
}

impl Login {
    pub fn is_brand_channel(&self) -> bool {
        self.page.is_some()
    }

    /// The first session's own identity, not a brand channel.
    pub fn is_primary(&self) -> bool {
        self.page.is_none() && self.session_index.as_deref().is_none_or(|i| i == "0")
    }

    /// The same Google login and channel, whatever cookies were renewed since.
    pub fn same_account(&self, other: &Login) -> bool {
        sapisid(&self.cookie).is_some_and(|id| sapisid(&other.cookie) == Some(id))
            && self.page == other.page
            && self.session_index == other.session_index
    }

    /// Which browser login this session asks as, defaulting to `"0"`.
    pub fn auth_user(&self) -> &str {
        self.session_index.as_deref().unwrap_or("0")
    }

    // The channel goes in the body's `onBehalfOfUser`, never as `X-Goog-PageId`.
    fn auth_headers(&self, origin: &str) -> impl Iterator<Item = (&'static str, Cow<'_, str>)> {
        let auth = cached_authorization(&self.cookie, origin, unix_secs());
        [
            Some((COOKIE.as_str(), Cow::Borrowed(self.cookie.as_str()))),
            auth.map(|a| ("Authorization", Cow::Owned(a))),
            Some(("X-Goog-AuthUser", Cow::Borrowed(self.auth_user()))),
        ]
        .into_iter()
        .flatten()
    }

    pub fn sign(&self, request: reqwest::RequestBuilder, origin: &str) -> reqwest::RequestBuilder {
        (self.auth_headers(origin)).fold(request, |r, (name, value)| r.header(name, &*value))
    }
}

struct CachedAuth {
    // A hash, so no copy of the cookie outlives sign-out.
    cookie: u64,
    origin: String,
    time: u64,
    header: Option<String>,
}

/// Reuses the derived `SAPISIDHASH` header across requests landing in the same Unix second.
fn cached_authorization(cookie: &str, origin: &str, now: u64) -> Option<String> {
    static CACHE: Mutex<Option<CachedAuth>> = Mutex::new(None);
    let cookie_hash = BuildHasherDefault::<DefaultHasher>::default().hash_one(cookie);
    {
        let guard = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = guard.as_ref()
            && entry.time == now
            && entry.origin == origin
            && entry.cookie == cookie_hash
        {
            return entry.header.clone();
        }
    }
    let header = authorization(cookie, origin, now);
    let mut guard = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    *guard = Some(CachedAuth {
        cookie: cookie_hash,
        origin: origin.to_owned(),
        time: now,
        header: header.clone(),
    });
    header
}

fn has_essential_cookie(header: &str) -> bool {
    let Some((name, _)) = header.split_once('=') else {
        return false;
    };
    let name = name.trim();
    ESSENTIAL_COOKIES.contains(&name)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Session {
    id: u64,
    #[serde(flatten)]
    login: Login,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account: Option<Account>,
    /// Unix seconds when this login's cookies were last rotated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    renewed_at: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Sessions {
    list: Vec<Session>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    active: Option<u64>,
    /// Kept, so a removed login's ID never comes back to name another one.
    #[serde(default)]
    next: u64,
}

impl Sessions {
    fn from_legacy(login: Login, renewed_at: Option<u64>) -> Self {
        let mut sessions = Self {
            list: vec![Session {
                id: 1,
                login,
                account: None,
                renewed_at,
            }],
            active: Some(1),
            next: 2,
        };
        sessions.sanitize();
        sessions
    }

    /// Prunes cookies, drops page IDs that aren't, and repairs a dangling active ID.
    fn sanitize(&mut self) {
        for session in &mut self.list {
            session.login.cookie = prune_cookies(&session.login.cookie);
            if session
                .login
                .page
                .as_deref()
                .is_some_and(|p| !is_page_id(p))
            {
                session.login.page = None;
            }
        }
        if self.current().is_none() {
            self.active = self.list.first().map(|s| s.id);
        }
    }

    fn current(&self) -> Option<&Session> {
        let active = self.active?;
        self.list.iter().find(|s| s.id == active)
    }

    fn current_index(&self) -> Option<usize> {
        let active = self.active?;
        self.list.iter().position(|s| s.id == active)
    }

    /// Above every ID handed out, even to logins since removed; a file
    /// without `next` starts above its highest ID.
    fn take_id(&mut self) -> u64 {
        let id = self
            .list
            .iter()
            .map(|s| s.id.saturating_add(1))
            .fold(self.next.max(1), u64::max);
        self.next = id.saturating_add(1);
        id
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Stored {
    Multi(Sessions),
    Legacy(Login),
}

fn parse_stored(text: &str, legacy_renewed: impl FnOnce() -> Option<u64>) -> Option<Sessions> {
    Some(match serde_json::from_str::<Stored>(text).ok()? {
        Stored::Multi(mut sessions) => {
            sessions.sanitize();
            sessions
        }
        Stored::Legacy(login) => Sessions::from_legacy(login, legacy_renewed()),
    })
}

fn legacy_renewed_at(dir: &Path) -> Option<u64> {
    std::fs::metadata(dir.join(LEGACY_RENEWED_FILE))
        .and_then(|m| m.modified())
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

/// How long until the next cookie rotation; none if overdue or the clock moved back.
fn renewal_left(renewed_at: Option<u64>, now: u64, every: Duration) -> Duration {
    renewed_at
        .and_then(|at| now.checked_sub(at))
        .map_or(Duration::ZERO, |since| {
            every.saturating_sub(Duration::from_secs(since))
        })
}

struct StoreState {
    sessions: Sessions,
    /// The active login, shared, so each signed-in request takes it without copying the cookie.
    current: Option<Arc<Login>>,
    /// Bumped whenever the active login or channel changes.
    revision: u64,
}

impl StoreState {
    fn new(sessions: Sessions) -> Self {
        let current = sessions.current().map(|s| Arc::new(s.login.clone()));
        Self {
            sessions,
            current,
            revision: 0,
        }
    }

    fn sync_current(&mut self) {
        self.current = self.sessions.current().map(|s| Arc::new(s.login.clone()));
    }

    fn bump_revision(&mut self) -> u64 {
        self.revision = self.revision.wrapping_add(1);
        self.revision
    }
}

#[derive(Clone, Copy)]
enum RemoveMode {
    OnlyActive,
    OnlyInactive,
}

/// The logins, kept encrypted in the data folder.
pub(super) struct Store {
    path: PathBuf,
    state: RwLock<StoreState>,
    /// One save at a time, so an older copy never overwrites a newer one.
    saving: Mutex<()>,
    /// Since read or saved, so a file that failed to read is never written over.
    changed: AtomicBool,
}

pub type ActiveSnapshot<T> = (u64, Option<String>, Option<Account>, T);

impl Store {
    pub fn load(dir: &Path) -> Self {
        let path = dir.join(FILE);
        let sessions = match secret::read(&path) {
            Some(text) => parse_stored(&text, || legacy_renewed_at(dir)).unwrap_or_default(),
            // Not over one that failed to read.
            None if matches!(std::fs::metadata(&path), Err(e) if e.kind() == std::io::ErrorKind::NotFound) => {
                migrate(dir, &path).unwrap_or_default()
            }
            None => Sessions::default(),
        };
        Self {
            path,
            state: RwLock::new(StoreState::new(sessions)),
            saving: Mutex::default(),
            changed: AtomicBool::default(),
        }
    }

    pub fn get(&self) -> Option<Arc<Login>> {
        self.read().current.clone()
    }

    /// Makes `login` the active one and saves it. The same login and channel
    /// signed in again takes over its old entry and ID rather than adding one.
    pub fn add(&self, mut login: Login) -> u64 {
        login.cookie = prune_cookies(&login.cookie);
        if login.page.as_deref().is_some_and(|p| !is_page_id(p)) {
            login.page = None;
        }
        let renewed_at = Some(unix_secs());
        let id = {
            let mut state = self.write();
            let sessions = &mut state.sessions;
            let id = match sessions
                .list
                .iter()
                .position(|s| s.login.same_account(&login))
            {
                Some(at) => {
                    let session = &mut sessions.list[at];
                    session.login = login;
                    session.renewed_at = renewed_at;
                    session.id
                }
                None => {
                    let id = sessions.take_id();
                    sessions.list.push(Session {
                        id,
                        login,
                        account: None,
                        renewed_at,
                    });
                    id
                }
            };
            sessions.active = Some(id);
            state.sync_current();
            state.bump_revision();
            self.changed.store(true, Ordering::Relaxed);
            id
        };
        self.save();
        id
    }

    fn remove_locked(&self, id: u64, mode: RemoveMode) -> (bool, u64) {
        let mut state = self.write();
        let is_active = state.sessions.active == Some(id);
        match mode {
            RemoveMode::OnlyActive if !is_active => return (false, state.revision),
            RemoveMode::OnlyInactive if is_active => return (false, state.revision),
            _ => {}
        }
        let before = state.sessions.list.len();
        state.sessions.list.retain(|s| s.id != id);
        if state.sessions.list.len() == before {
            return (false, state.revision);
        }
        let revision = if is_active {
            state.sessions.active = state.sessions.list.first().map(|s| s.id);
            state.sync_current();
            state.bump_revision()
        } else {
            state.revision
        };
        self.changed.store(true, Ordering::Relaxed);
        (true, revision)
    }

    /// Only while inactive, so a switch meanwhile never loses its active login.
    pub fn remove_inactive(&self, id: u64) -> bool {
        let (removed, _) = self.remove_locked(id, RemoveMode::OnlyInactive);
        if removed {
            self.save();
        }
        removed
    }

    /// Signs out of `id` should it still be active, returning the new revision.
    pub fn remove_matching(&self, id: u64) -> Option<u64> {
        let (removed, revision) = self.remove_locked(id, RemoveMode::OnlyActive);
        if removed {
            self.save();
            Some(revision)
        } else {
            None
        }
    }

    #[cfg(test)]
    pub fn sign_out(&self) -> bool {
        self.active_id()
            .is_some_and(|id| self.remove_matching(id).is_some())
    }

    pub fn activate(&self, id: u64) -> bool {
        let changed = {
            let mut state = self.write();
            if state.sessions.active == Some(id) || !state.sessions.list.iter().any(|s| s.id == id)
            {
                return false;
            }
            state.sessions.active = Some(id);
            state.sync_current();
            state.bump_revision();
            self.changed.store(true, Ordering::Relaxed);
            true
        };
        if changed {
            self.save();
        }
        changed
    }

    /// Changes the channel only while `for_id` is still the active login.
    pub fn choose_page(&self, for_id: u64, page: Option<String>) -> bool {
        if page.as_deref().is_some_and(|p| !is_page_id(p)) {
            return false;
        }
        let changed = {
            let mut state = self.write();
            if state.sessions.active != Some(for_id) {
                return false;
            }
            let Some(index) = state.sessions.current_index() else {
                return false;
            };
            if state.sessions.list[index].login.page == page {
                return false;
            }
            state.sessions.list[index].login.page = page;
            state.sessions.list[index].account = None;
            state.sync_current();
            state.bump_revision();
            self.changed.store(true, Ordering::Relaxed);
            true
        };
        if changed {
            self.save();
        }
        changed
    }

    /// Keeps `account` only while the login and channel it was asked for are still active.
    pub fn remember(&self, account: Account, for_id: u64, for_page: Option<&str>) {
        let mutated = {
            let mut state = self.write();
            if state.sessions.active != Some(for_id) {
                return;
            }
            let Some(index) = state.sessions.current_index() else {
                return;
            };
            if state.sessions.list[index].login.page.as_deref() != for_page {
                return;
            }
            let before = state.sessions.clone();
            let handle = account.handle.clone();
            state.sessions.list[index].account = Some(account);
            // Not brand channels, which different Google logins can share.
            if let Some(handle) = handle
                && state.sessions.list[index].login.page.is_none()
            {
                state.sessions.list.retain(|s| {
                    s.id == for_id
                        || s.login.page.is_some()
                        || s.account.as_ref().and_then(|a| a.handle.as_deref())
                            != Some(handle.as_str())
                });
            }
            if state.sessions != before {
                self.changed.store(true, Ordering::Relaxed);
                true
            } else {
                false
            }
        };
        if mutated {
            self.save();
        }
    }

    /// Writes the logins, should they have changed.
    pub fn save(&self) {
        let _one = self.saving.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.changed.swap(false, Ordering::Relaxed) {
            return;
        }
        let sessions = self.read().sessions.clone();
        if let Err(e) = save_sessions(&self.path, &sessions) {
            log::warn!("could not save the sign-in: {e}");
            self.changed.store(true, Ordering::Relaxed);
        }
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, StoreState> {
        self.state.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, StoreState> {
        self.state.write().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn has_login(&self) -> bool {
        self.read().current.is_some()
    }

    pub fn is_primary(&self) -> bool {
        self.read()
            .current
            .as_deref()
            .is_some_and(Login::is_primary)
    }

    pub fn is_brand_channel(&self) -> bool {
        self.read()
            .current
            .as_deref()
            .is_some_and(Login::is_brand_channel)
    }

    pub fn revision(&self) -> u64 {
        self.read().revision
    }

    pub fn active_id(&self) -> Option<u64> {
        self.read().sessions.current().map(|s| s.id)
    }

    #[cfg(test)]
    fn active_page(&self) -> Option<String> {
        self.read().current.as_deref().and_then(|l| l.page.clone())
    }

    pub fn active_account(&self) -> Option<Account> {
        self.read().sessions.current()?.account.clone()
    }

    /// The active login's ID and channel, read together.
    pub fn active_identity(&self) -> Option<(u64, Option<String>)> {
        let state = self.read();
        let session = state.sessions.current()?;
        Some((session.id, session.login.page.clone()))
    }

    /// The active login's ID, channel, details and login, read together.
    pub fn active_snapshot(&self) -> Option<ActiveSnapshot<Arc<Login>>> {
        let state = self.read();
        let session = state.sessions.current()?;
        let login = Arc::clone(state.current.as_ref()?);
        Some((
            session.id,
            session.login.page.clone(),
            session.account.clone(),
            login,
        ))
    }

    pub fn accounts(&self) -> Vec<SignedInAccount> {
        let state = self.read();
        let active = state.sessions.active;
        state
            .sessions
            .list
            .iter()
            .map(|s| SignedInAccount {
                id: s.id,
                account: s.account.clone(),
                page: s.login.page.clone(),
                is_active: Some(s.id) == active,
            })
            .collect()
    }

    /// Takes in `Set-Cookie` values answered to a request that sent `sent`,
    /// into every login sharing its cookie jar, active or not.
    pub fn take_cookies<'a>(
        &self,
        sent: &str,
        set_cookie: impl IntoIterator<Item = &'a str>,
    ) -> bool {
        // Fast-scan before taking the write lock so tracking cookies skip locking altogether.
        let set_cookie: Vec<&str> = set_cookie
            .into_iter()
            .filter(|h| has_essential_cookie(h))
            .collect();
        if set_cookie.is_empty() {
            return false;
        }
        let Some(login) = sapisid(sent) else {
            return false;
        };
        let mut state = self.write();
        let mut changed = false;
        for session in &mut state.sessions.list {
            if sapisid(&session.login.cookie) != Some(login) {
                continue;
            }
            if let Some(cookie) =
                merge_set_cookies(&session.login.cookie, set_cookie.iter().copied())
            {
                session.login.cookie = cookie;
                changed = true;
            }
        }
        if changed {
            state.sync_current();
            self.changed.store(true, Ordering::Relaxed);
        }
        changed
    }

    /// Notes a renewal of `sent`'s cookie jar on every login sharing it, and saves.
    pub fn note_renewal(&self, sent: &str) -> bool {
        let Some(login) = sapisid(sent) else {
            return false;
        };
        let now = Some(unix_secs());
        let matched = {
            let mut state = self.write();
            let mut matched = false;
            for session in &mut state.sessions.list {
                if sapisid(&session.login.cookie) == Some(login) {
                    session.renewed_at = now;
                    matched = true;
                }
            }
            if matched {
                self.changed.store(true, Ordering::Relaxed);
            }
            matched
        };
        if matched {
            self.save();
        }
        matched
    }

    /// Time left until the active login is due a renewal; the full interval signed out.
    pub fn renewal_due(&self, every: Duration) -> Duration {
        let state = self.read();
        match state.sessions.current() {
            Some(session) => renewal_left(session.renewed_at, unix_secs(), every),
            None => every,
        }
    }
}

fn save_sessions(path: &Path, sessions: &Sessions) -> std::io::Result<()> {
    if sessions.list.is_empty() {
        // An older version's copy would sign back in.
        let _ = std::fs::remove_file(path.with_file_name(OLD_FILE));
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    } else {
        secret::write(path, &serde_json::to_string(sessions)?)
    }
}

/// Moves an older version's sign-in to `path`, leaving it should that fail.
fn migrate(dir: &Path, path: &Path) -> Option<Sessions> {
    #[derive(Deserialize)]
    struct Old {
        auth_cookie: Option<Login>,
    }
    let old = dir.join(OLD_FILE);
    let login = serde_json::from_str::<Old>(&secret::read(&old)?)
        .ok()?
        .auth_cookie;
    let Some(login) = login else {
        let _ = std::fs::remove_file(old);
        return None;
    };
    let sessions = Sessions::from_legacy(login, legacy_renewed_at(dir));
    if save_sessions(path, &sessions).is_ok() {
        let _ = std::fs::remove_file(old);
    }
    Some(sessions)
}

/// The text between `key` and the next quote.
pub(super) fn quoted<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let start = text.find(key)? + key.len();
    Some(&text[start..start + text[start..].find('"')?])
}

/// Which login and channel `cookie` asks as, from YouTube's page; `None` if no one.
pub(super) async fn session(cookie: String) -> Result<Option<Login>, Error> {
    let request = crate::http::client()
        .get("https://www.youtube.com/results?search_query=")
        .header(USER_AGENT, WEB_USER_AGENT)
        .header(COOKIE, &cookie);
    let fail = |e: crate::http::FetchError| Error::Failed(format!("the sign-in check: {e}").into());
    let unexpected = || Error::Failed("YouTube's page has changed".into());
    let response = (request.send().await)
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| fail(e.into()))?;
    // A redirect elsewhere drops the cookie, so its page can't say.
    if response.url().host_str() != Some("www.youtube.com") {
        return Err(unexpected());
    }
    let (mut session_id, mut signed_out) = (false, false);
    let (mut datasync_id, mut session_index) = (None, None);
    super::scan_page(response, 16 << 20, super::SCAN_OVERLAP, |html| {
        session_id = session_id || html.contains("\"USER_SESSION_ID\":\"");
        signed_out = signed_out || html.contains("\"LOGGED_IN\":false");
        let take = |found: &mut Option<String>, key: &str| {
            if found.is_none() {
                *found = quoted(html, key).map(str::to_owned);
            }
            found.is_some()
        };
        let has_datasync = take(&mut datasync_id, "\"datasyncId\":\"");
        let has_index = take(&mut session_index, "\"SESSION_INDEX\":\"");
        // Never stops at "LOGGED_IN":false, as the session ID may still follow it.
        session_id && has_datasync && has_index
    })
    .await
    .map_err(|e| fail(e.into()))?;
    if !session_id {
        // Only a page saying so signs out, not a consent page or a renamed key.
        return if signed_out {
            Ok(None)
        } else {
            Err(unexpected())
        };
    }
    // "channel||user" for a brand channel, "user||" for the login's own.
    let (first, second) = datasync_id
        .as_deref()
        .and_then(|id| id.split_once("||"))
        .ok_or_else(unexpected)?;
    let session_index = session_index
        .filter(|i| !i.is_empty() && i.bytes().all(|b| b.is_ascii_digit()))
        .ok_or_else(unexpected)?;
    let page = match second {
        "" => None,
        _ if is_page_id(first) => Some(first.to_owned()),
        // Not the login's own channel in its place, which the user didn't pick.
        _ => return Err(unexpected()),
    };
    Ok(Some(Login {
        cookie,
        page,
        session_index: Some(session_index),
    }))
}

/// A `Cookie` header's value, pasted or from a Netscape cookie file's
/// youtube.com-wide cookies.
pub(super) fn cookie_header(text: &str) -> Result<String, Error> {
    let cookie = if text.contains('\t') {
        let mut pairs = Vec::new();
        for line in text.lines() {
            // Not the end: an empty value leaves a trailing tab.
            let line = line.trim_start();
            let line = match line.strip_prefix("#HttpOnly_") {
                Some(line) => line,
                None if line.is_empty() || line.starts_with('#') => continue,
                None => line,
            };
            let fields: Vec<&str> = line.split('\t').collect();
            let [domain, subdomains, path, _secure, _expires, name, value] = fields[..] else {
                return Err(Error::Failed("that isn't a cookie file".into()));
            };
            if domain == ".youtube.com" && subdomains.eq_ignore_ascii_case("true") && path == "/" {
                pairs.push(format!("{name}={value}"));
            }
        }
        pairs.join("; ")
    } else {
        let text = text.trim();
        // HTTP/2 copies it lower case.
        let named = text
            .get(..7)
            .is_some_and(|n| n.eq_ignore_ascii_case("cookie:"));
        text[if named { 7 } else { 0 }..].trim().to_owned()
    };
    if cookie.is_empty() {
        return Err(Error::Failed("no YouTube cookies".into()));
    }
    Ok(prune_cookies(&cookie))
}

/// `cookie` pruned to essential names with youtube.com-wide updates and safe
/// non-login deletions applied, or `None` if nothing changes.
fn merge_set_cookies<'s>(
    cookie: &str,
    set_cookie: impl IntoIterator<Item = &'s str>,
) -> Option<String> {
    let this_year = time::OffsetDateTime::now_utc().year();
    let existing: Vec<(&str, &str)> = cookie
        .split(';')
        .filter_map(|c| c.trim().split_once('='))
        .collect();
    let mut jar: Vec<(&str, &str)> = existing
        .iter()
        .copied()
        .filter(|(n, _)| ESSENTIAL_COOKIES.contains(n))
        .collect();
    let mut changed = jar.len() != existing.len();
    for line in set_cookie {
        let mut attrs = line.split(';').map(|a| {
            let a = a.trim();
            a.split_once('=').unwrap_or((a, ""))
        });
        let Some((name, value)) = attrs.next() else {
            continue;
        };
        let mut domain_wide = false;
        let mut deleted = value.is_empty();
        for (key, v) in attrs {
            if key.eq_ignore_ascii_case("domain") {
                domain_wide = v
                    .trim_start_matches('.')
                    .eq_ignore_ascii_case("youtube.com");
            } else if key.eq_ignore_ascii_case("max-age") {
                deleted |= v.parse::<i64>().is_ok_and(|s| s <= 0);
            } else if key.eq_ignore_ascii_case("expires") {
                // Google deletes with a date in 1970, so the year is enough.
                deleted |= v
                    .split(|c: char| !c.is_ascii_digit())
                    .find(|t| t.len() == 4)
                    .and_then(|y| y.parse::<i32>().ok())
                    .is_some_and(|y| y < this_year);
            }
        }
        if name.is_empty() || !domain_wide || !ESSENTIAL_COOKIES.contains(&name) {
            continue;
        }
        if deleted {
            // Never a cookie that signs in, so only an explicit sign-out ends a session.
            if DELETABLE_COOKIES.contains(&name) {
                let before = jar.len();
                jar.retain(|(n, _)| *n != name);
                changed |= jar.len() != before;
            }
            continue;
        }
        match jar.iter_mut().find(|(n, _)| *n == name) {
            Some((_, v)) if *v == value => {}
            Some((_, v)) => {
                *v = value;
                changed = true;
            }
            None => {
                jar.push((name, value));
                changed = true;
            }
        }
    }
    changed.then(|| {
        jar.iter()
            .map(|(n, v)| format!("{n}={v}"))
            .collect::<Vec<_>>()
            .join("; ")
    })
}

/// The `responseContext` JSON object when it leads the response, else the full body.
fn response_context(body: &str) -> &str {
    const KEY: &str = "\"responseContext\":";
    const HEAD_LIMIT: usize = 64;
    const MAX_CONTEXT: usize = 32 * 1024;
    let mut head_end = body.len().min(HEAD_LIMIT);
    while head_end > 0 && !body.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let Some(key_pos) = body[..head_end].find(KEY) else {
        return body;
    };
    let bytes = body.as_bytes();
    let mut i = key_pos + KEY.len();
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if bytes.get(i) != Some(&b'{') {
        return body;
    }
    let start = i;
    let limit = bytes.len().min(start + MAX_CONTEXT);
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    while i < limit {
        let b = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
        } else {
            match b {
                b'"' => in_string = true,
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return &body[start..=i];
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    body
}

/// Whether an answer was served signed out, as one to an ended session is.
pub fn answered_signed_out(body: &str) -> bool {
    response_context(body).contains(r#""key":"logged_in","value":"0""#)
}

/// Whether an answer was served signed in, so the account's state in it counts.
pub fn logged_in(body: &str) -> bool {
    response_context(body).contains(r#""key":"logged_in","value":"1""#)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_answers_served_signed_out() {
        let context = |logged_in| {
            format!(
                r#"{{"responseContext":{{"serviceTrackingParams":[{{"service":"GFEEDBACK",
                "params":[{{"key":"browse_id","value":"FEmusic_home"}},
                {{"key":"logged_in","value":"{logged_in}"}}]}}]}}}}"#
            )
        };
        assert!(answered_signed_out(&context("0")) && !logged_in(&context("0")));
        assert!(!answered_signed_out(&context("1")) && logged_in(&context("1")));
        assert!(!answered_signed_out("{}") && !logged_in("{}"));

        // Leading responseContext bounds the scan; escaped braces inside strings don't terminate early.
        let with_escaped = r#"{"responseContext":{"visitorData":"a\"}\"b","serviceTrackingParams":[{"params":[{"key":"logged_in","value":"1"}]}]},"contents":{"big":"padding"}}"#;
        assert!(logged_in(with_escaped) && !answered_signed_out(with_escaped));

        // Trailing responseContext falls back to scanning the full body.
        let trailing = format!(
            r#"{{"actions":[{{"padding":"{}"}}],"responseContext":{{"serviceTrackingParams":[{{"params":[{{"key":"logged_in","value":"0"}}]}}]}}}}"#,
            "x".repeat(80)
        );
        assert!(answered_signed_out(&trailing) && !logged_in(&trailing));
    }

    #[test]
    fn merge_set_cookies_prunes_and_allows_non_login_deletions_only() {
        let cookie = "PREF=bloat; SID=a; __Secure-1PSIDTS=old; SAPISID=s";
        let merged = merge_set_cookies(
            cookie,
            [
                "__Secure-1PSIDTS=new; Domain=.youtube.com; Path=/; Secure; HttpOnly",
                "SIDCC=c; expires=Fri, 19-Nov-2099 10:00:00 GMT; path=/; domain=youtube.com",
                "SID=EXPIRED; Domain=.youtube.com; Expires=Thu, 01-Jan-1970 00:00:10 GMT",
                "SAPISID=gone; Domain=.youtube.com; Max-Age=0",
                "YSC=host-only; Path=/",
                "PREF=other; Domain=.youtube.com",
                "NID=z; Domain=.google.com",
            ],
        );
        assert_eq!(
            merged.as_deref(),
            Some("SID=a; __Secure-1PSIDTS=new; SAPISID=s; SIDCC=c"),
            "non-essential bloat drops while the expired SID and SAPISID stay"
        );
        let clean = "SID=a; __Secure-1PSIDTS=old; SAPISID=s";
        assert_eq!(
            merge_set_cookies(clean, ["SID=a; Domain=.youtube.com"]),
            None,
            "nothing changed"
        );
        for kept in ["__Secure-1PSIDTS", "SID", "SAPISID"] {
            let deletion = format!("{kept}=; Domain=.youtube.com; Max-Age=0");
            assert_eq!(
                merge_set_cookies(clean, [deletion.as_str()]),
                None,
                "a cookie that signs in is never deleted"
            );
        }
        assert_eq!(
            merge_set_cookies(
                "SID=a; SIDCC=c; SAPISID=s",
                ["SIDCC=; Domain=.youtube.com; Max-Age=0"]
            )
            .as_deref(),
            Some("SID=a; SAPISID=s"),
            "one that doesn't is"
        );
    }

    #[test]
    fn prunes_non_essential_cookies_preserving_session() {
        let bloated = "VISITOR_INFO1_LIVE=xyz; SID=a; PREF=f4=4000000; SAPISID=s; YSC=1; SOCS=ok";
        assert_eq!(prune_cookies(bloated), "SID=a; SAPISID=s; SOCS=ok");
        assert_eq!(
            prune_cookies("PREF=1; __Secure-1PAPISID=p; YSC=2"),
            "__Secure-1PAPISID=p"
        );
    }

    #[test]
    fn pruned_falls_back_when_no_session_cookies() {
        let weird = "SID=a; PREF=keep_me";
        assert_eq!(prune_cookies(weird), weird);
    }

    #[test]
    fn reads_pasted_cookies_and_cookie_files() {
        assert_eq!(
            cookie_header(" Cookie: SID=a; HSID=b ").unwrap(),
            "SID=a; HSID=b"
        );
        let file = "# Netscape HTTP Cookie File\n\
            .youtube.com\tTRUE\t/\tTRUE\t0\tSID\ta\n\
            #HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t0\tHSID\tb\n\
            music.youtube.com\tFALSE\t/\tTRUE\t0\tYSC\tc\n\
            .google.com\tTRUE\t/\tTRUE\t0\tNID\td\n";
        assert_eq!(cookie_header(file).unwrap(), "SID=a; HSID=b");
        assert_eq!(
            cookie_header(".youtube.com\tTRUE\t/\tTRUE\t0\tPREF\t\r\n").unwrap(),
            "PREF=",
            "an empty value"
        );
        assert_eq!(cookie_header("cookie: SID=a").unwrap(), "SID=a");
        assert!(cookie_header("a\tb").is_err(), "too few fields");
        assert!(cookie_header("  ").is_err());
    }

    #[test]
    fn tells_the_primary_identity_from_others() {
        let login = |page: Option<&str>, index: Option<&str>| Login {
            cookie: String::new(),
            page: page.map(str::to_owned),
            session_index: index.map(str::to_owned),
        };
        assert!(login(None, None).is_primary());
        assert!(login(None, Some("0")).is_primary());
        assert!(
            !login(None, Some("1")).is_primary(),
            "another login in the jar"
        );
        assert!(
            !login(Some("12345"), Some("0")).is_primary(),
            "a brand channel"
        );
        assert!(login(Some("12345"), Some("0")).is_brand_channel());
        assert!(!login(None, Some("0")).is_brand_channel());

        let signed = |cookie: &str, page: Option<&str>| Login {
            cookie: cookie.into(),
            ..login(page, Some("0"))
        };
        let first = signed("SID=a; SAPISID=one", None);
        assert!(
            first.same_account(&signed("SID=b; SAPISID=one", None)),
            "renewed"
        );
        assert!(!first.same_account(&signed("SAPISID=two", None)));
        assert!(
            !first.same_account(&signed("SAPISID=one", Some("12345"))),
            "a brand channel"
        );
        assert!(
            !login(None, None).same_account(&login(None, None)),
            "no login named"
        );
    }

    fn test_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lily-auth-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn keeps_an_older_versions_sign_in() {
        let dir = test_dir("old-cache");
        std::fs::write(dir.join(LEGACY_RENEWED_FILE), b"").unwrap();
        secret::write(
            &dir.join(OLD_FILE),
            r#"{"clients":{},"auth_cookie":{"cookie":"SAPISID=a; PREF=bloat","account_syncid":"12345","session_index":"0"}}"#,
        )
        .unwrap();
        let store = Store::load(&dir);
        let login = store.get().expect("moved across");
        assert_eq!(login.cookie, "SAPISID=a");
        assert_eq!(login.page.as_deref(), Some("12345"));
        assert!(!login.is_primary(), "the channel kept");
        assert!(store.is_brand_channel());
        assert!(
            store.renewal_due(Duration::from_secs(3600)) > Duration::from_secs(3590),
            "legacy renewal timestamp seeded"
        );
        assert!(!dir.join(OLD_FILE).exists() && dir.join(FILE).exists());
        assert!(Store::load(&dir).get().is_some(), "read from the new file");
        store.sign_out();
        assert!(!dir.join(FILE).exists(), "signing out removes it");
        std::fs::write(dir.join(FILE), "unreadable").unwrap();
        Store::load(&dir).save();
        assert!(dir.join(FILE).exists(), "one that won't read is kept");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrates_legacy_single_login_file_and_protects_corrupt_json() {
        let dir = test_dir("legacy-single");
        std::fs::write(dir.join(LEGACY_RENEWED_FILE), b"").unwrap();
        secret::write(
            &dir.join(FILE),
            r#"{"cookie":"SAPISID=a; PREF=bloat","channel_syncid":"98765","session_index":"1"}"#,
        )
        .unwrap();
        let store = Store::load(&dir);
        assert_eq!(store.active_id(), Some(1));
        let login = store.get().expect("migrated legacy Login");
        assert_eq!(login.cookie, "SAPISID=a");
        assert_eq!(login.page.as_deref(), Some("98765"));
        assert_eq!(login.auth_user(), "1");
        assert!(store.renewal_due(Duration::from_secs(3600)) > Duration::from_secs(3590));

        // corrupt JSON inside valid DPAPI stays untouched when nothing mutates it
        secret::write(&dir.join(FILE), "not valid json").unwrap();
        let before = std::fs::read(dir.join(FILE)).unwrap();
        let corrupt = Store::load(&dir);
        assert!(!corrupt.has_login());
        corrupt.save();
        assert_eq!(std::fs::read(dir.join(FILE)).unwrap(), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn moves_the_one_old_cookie_into_the_list() {
        let legacy = Login {
            cookie: "SAPISID=abc; PREF=bloat".into(),
            page: None,
            session_index: None,
        };
        let migrated = Sessions::from_legacy(legacy, None);
        let session = migrated.list.first().expect("single migrated session");
        assert_eq!(migrated.list.len(), 1);
        assert_eq!(migrated.active, Some(session.id));
        assert_eq!(session.login.cookie, "SAPISID=abc");
        assert_eq!(session.login.page, None);
        assert_eq!(session.account, None);
        let encoded = serde_json::to_string(&migrated).unwrap();
        assert_eq!(
            parse_stored(&encoded, || None),
            Some(migrated),
            "reads back as saved"
        );
    }

    #[test]
    fn reads_saved_sessions_safely() {
        let saved = Sessions {
            list: vec![
                Session {
                    id: 1,
                    login: Login {
                        cookie: "SAPISID=a; NID=big".into(),
                        page: Some("1234".into()),
                        session_index: None,
                    },
                    account: None,
                    renewed_at: None,
                },
                Session {
                    id: 2,
                    login: Login {
                        cookie: "SAPISID=b".into(),
                        page: Some("12\"}".into()),
                        session_index: None,
                    },
                    account: None,
                    renewed_at: None,
                },
            ],
            active: Some(99),
            next: 0,
        };
        let encoded = serde_json::to_string(&saved).unwrap();
        let read = parse_stored(&encoded, || None).unwrap();
        assert_eq!(read.active, Some(1), "dangling active falls back to first");
        let cookies: Vec<&str> = read.list.iter().map(|s| s.login.cookie.as_str()).collect();
        let pages: Vec<Option<&str>> = read.list.iter().map(|s| s.login.page.as_deref()).collect();
        assert_eq!(cookies, ["SAPISID=a", "SAPISID=b"]);
        assert_eq!(pages, [Some("1234"), None], "non-digit page IDs dropped");
        assert_eq!(parse_stored("not json", || None), None);
        assert_eq!(parse_stored("{}", || None), None);
        assert!(is_page_id("12345") && !is_page_id("") && !is_page_id("12a"));
    }

    #[test]
    fn switches_between_logins_and_channels() {
        let dir = test_dir("switch-channels");
        let store = Store::load(&dir);
        let first = store.add(Login {
            cookie: "SAPISID=one".into(),
            page: None,
            session_index: None,
        });
        assert_eq!(store.active_id(), Some(first));
        let second = store.add(Login {
            cookie: "SAPISID=two".into(),
            page: None,
            session_index: None,
        });
        assert_eq!(store.get().unwrap().cookie, "SAPISID=two");
        assert!(!store.choose_page(first, Some("98765".into())), "wrong id");
        assert!(store.choose_page(second, Some("98765".into())));
        assert!(store.has_login());
        assert_eq!(store.active_page().as_deref(), Some("98765"));
        assert!(
            !store.choose_page(second, Some("98765".into())),
            "unchanged"
        );
        assert!(
            !store.choose_page(second, Some("x1".into())),
            "not a page ID"
        );
        assert!(store.activate(first));
        assert!(!store.activate(first), "already active");
        assert!(!store.activate(999), "missing session");
        assert_eq!(store.get().unwrap().cookie, "SAPISID=one");
        assert!(store.has_login());
        assert_eq!(store.active_page(), None);
        assert!(
            store.take_cookies("SAPISID=two", ["SIDCC=late; Domain=.youtube.com"]),
            "a renewal answered after switching away goes to its own login"
        );
        assert_eq!(store.get().unwrap().cookie, "SAPISID=one");
        assert!(!store.take_cookies("SAPISID=nobody", ["SIDCC=x; Domain=.youtube.com"]));
        assert!(store.take_cookies("SAPISID=one", ["SIDCC=new; Domain=.youtube.com"]));
        assert_eq!(store.get().unwrap().cookie, "SAPISID=one; SIDCC=new");
        let one = Account {
            name: "One".into(),
            handle: Some("@one".into()),
            photo: None,
        };
        store.remember(one.clone(), first, None);
        assert_eq!(store.active_account(), Some(one));
        assert_eq!(
            store
                .accounts()
                .into_iter()
                .find(|a| a.id == first)
                .and_then(|a| a.account)
                .map(|a| a.name),
            Some("One".into())
        );

        // switching channel clears stale cached account metadata
        assert!(store.choose_page(first, Some("555".into())));
        assert_eq!(store.active_account(), None);
        assert!(store.choose_page(first, None));

        // targeted sign-out ignores non-active ids and returns the new active revision
        let rev_before = store.revision();
        assert_eq!(store.remove_matching(second), None);
        assert_eq!(store.revision(), rev_before);
        assert_eq!(store.active_id(), Some(first));
        assert_eq!(store.accounts().len(), 2);

        // signing out hands over to the remaining login with its brand channel intact
        let rev_after = store.remove_matching(first).expect("removed active");
        assert_eq!(rev_after, rev_before + 1);
        assert_eq!(store.revision(), rev_after);
        assert_eq!(store.active_id(), Some(second));
        assert_eq!(store.get().unwrap().cookie, "SAPISID=two; SIDCC=late");
        assert!(store.has_login());
        assert_eq!(store.active_page().as_deref(), Some("98765"));
        let (snap_id, snap_page, snap_acct, snap_login) = store.active_snapshot().unwrap();
        assert_eq!(snap_id, second);
        assert_eq!(snap_page.as_deref(), Some("98765"));
        assert_eq!(snap_acct, None);
        assert_eq!(snap_login.cookie, "SAPISID=two; SIDCC=late");
        assert_eq!(snap_login.page, snap_page);

        // signing out the last login removes sign-in.bin
        assert!(store.sign_out());
        assert!(store.accounts().is_empty());
        assert!(!store.has_login());
        assert!(store.active_snapshot().is_none());
        assert!(!dir.join(FILE).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_never_migrates_legacy_cache_over_existing_unreadable_sign_in_file() {
        let dir = test_dir("no-clobber-migrate");
        std::fs::write(dir.join(FILE), b"locked-or-corrupt").unwrap();
        secret::write(
            &dir.join(OLD_FILE),
            r#"{"clients":{},"auth_cookie":{"cookie":"SAPISID=legacy"}}"#,
        )
        .unwrap();
        let store = Store::load(&dir);
        assert!(!store.has_login());
        store.save();
        assert_eq!(std::fs::read(dir.join(FILE)).unwrap(), b"locked-or-corrupt");
        assert!(dir.join(OLD_FILE).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remember_deduplicates_only_own_channels_with_matching_handles() {
        let dir = test_dir("remember-dedup");
        let store = Store::load(&dir);
        let a = store.add(Login {
            cookie: "SAPISID=a".into(),
            page: None,
            session_index: None,
        });
        let me = Account {
            name: "Alex".into(),
            handle: Some("@alex".into()),
            photo: None,
        };
        store.remember(me.clone(), a, None);

        // another login on a shared brand channel with the same handle must stay
        let shared = store.add(Login {
            cookie: "SAPISID=b".into(),
            page: Some("111".into()),
            session_index: None,
        });
        let brand = Account {
            name: "Band".into(),
            handle: Some("@band".into()),
            photo: None,
        };
        store.remember(brand.clone(), shared, Some("111"));
        let shared_second = store.add(Login {
            cookie: "SAPISID=c".into(),
            page: Some("111".into()),
            session_index: None,
        });
        store.remember(brand.clone(), shared_second, Some("111"));
        assert_eq!(store.accounts().len(), 3, "shared brand channel kept");

        // stale remember for a non-active login is ignored
        store.remember(
            Account {
                name: "Wrong".into(),
                handle: Some("@wrong".into()),
                photo: None,
            },
            a,
            None,
        );
        assert_eq!(
            store
                .accounts()
                .into_iter()
                .find(|s| s.id == a)
                .and_then(|s| s.account),
            Some(me.clone())
        );

        // stale brand-channel refresh finishing after switching back to own channel must not overwrite or dedup
        assert!(store.choose_page(shared_second, None));
        store.remember(
            Account {
                name: "Stale Brand".into(),
                handle: Some("@alex".into()),
                photo: None,
            },
            shared_second,
            Some("111"),
        );
        assert_eq!(store.active_account(), None);
        assert!(store.accounts().iter().any(|s| s.id == a));
        assert!(store.choose_page(shared_second, Some("111".into())));
        // stale own-channel or different brand-channel refresh must not overwrite the new channel either
        store.remember(
            Account {
                name: "Stale Own".into(),
                handle: Some("@own".into()),
                photo: None,
            },
            shared_second,
            None,
        );
        store.remember(
            Account {
                name: "Other Brand".into(),
                handle: Some("@other".into()),
                photo: None,
            },
            shared_second,
            Some("222"),
        );
        assert_eq!(store.active_account(), None);
        store.remember(brand, shared_second, Some("111"));

        // signing in again to the same own channel collapses the earlier duplicate
        let a_again = store.add(Login {
            cookie: "SAPISID=a2".into(),
            page: None,
            session_index: None,
        });
        store.remember(me, a_again, None);
        let ids: Vec<u64> = store.accounts().into_iter().map(|s| s.id).collect();
        assert_eq!(ids, [shared, shared_second, a_again]);

        // removing an inactive login keeps active intact and leaves active revision unchanged
        let rev_before = store.revision();
        assert!(!store.remove_inactive(a_again), "refuses to drop active");
        assert_eq!(store.revision(), rev_before);
        assert!(store.remove_inactive(shared));
        assert_eq!(store.revision(), rev_before);
        assert_eq!(store.active_id(), Some(a_again));
        assert!(!store.remove_inactive(9999));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tracks_renewal_due_independently_per_session() {
        let hour = Duration::from_secs(3600);
        assert_eq!(renewal_left(None, 10_000, hour), Duration::ZERO);
        assert_eq!(
            renewal_left(Some(9_400), 10_000, hour),
            Duration::from_secs(3_000)
        );
        assert_eq!(renewal_left(Some(2_000), 10_000, hour), Duration::ZERO);
        assert_eq!(renewal_left(Some(99_000), 10_000, hour), Duration::ZERO);

        let dir = test_dir("renewal-per-session");
        let store = Store::load(&dir);
        assert_eq!(
            store.renewal_due(hour),
            hour,
            "signed out waits full interval"
        );

        let first = store.add(Login {
            cookie: "SAPISID=one".into(),
            page: None,
            session_index: None,
        });
        assert!(store.renewal_due(hour) > Duration::from_secs(3590));
        // switching brand channels on the same login keeps its renewal timestamp
        assert!(store.choose_page(first, Some("42".into())));
        assert!(store.renewal_due(hour) > Duration::from_secs(3590));

        // a second session loaded without a renewal timestamp is due immediately
        let second = store.add(Login {
            cookie: "SAPISID=two".into(),
            page: None,
            session_index: None,
        });
        {
            let mut state = store.write();
            state.sessions.list[1].renewed_at = None;
        }
        assert_eq!(store.renewal_due(hour), Duration::ZERO);
        assert!(
            !store.note_renewal("SAPISID=nobody"),
            "unknown login ignored"
        );
        assert!(store.note_renewal("SAPISID=two"));
        assert!(store.renewal_due(hour) > Duration::from_secs(3590));

        // a renewal landing after switching away still counts for its own login
        store.write().sessions.list[0].renewed_at = None;
        assert!(store.note_renewal("SAPISID=one"));
        assert!(store.activate(first));
        assert!(store.renewal_due(hour) > Duration::from_secs(3590));
        assert!(store.remove_inactive(second));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn never_reuses_a_removed_logins_id() {
        let dir = test_dir("ids");
        let login = |cookie: &str| Login {
            cookie: cookie.into(),
            page: None,
            session_index: None,
        };
        let store = Store::load(&dir);
        let first = store.add(login("SAPISID=one"));
        let newest = store.add(login("SAPISID=two"));
        assert!(store.remove_matching(newest).is_some());
        let after = store.add(login("SAPISID=three"));
        assert!(after > newest, "not reused in this run");
        assert!(store.activate(first) && store.remove_inactive(after));
        let reloaded = Store::load(&dir);
        assert!(
            reloaded.add(login("SAPISID=four")) > after,
            "nor after a restart"
        );
        assert_eq!(
            reloaded.add(login("SAPISID=one")),
            first,
            "the same login signed in again keeps its entry"
        );
        assert_eq!(reloaded.accounts().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_multi_session_files_saved_before_next_was_kept() {
        let saved = r#"{"list":[{"id":3,"cookie":"SAPISID=a"},{"id":7,"cookie":"SAPISID=b","page":"111"}],"active":7}"#;
        let mut sessions = parse_stored(saved, || None).unwrap();
        assert_eq!(sessions.active, Some(7));
        assert_eq!(
            sessions.current().unwrap().login.page.as_deref(),
            Some("111")
        );
        assert_eq!(sessions.take_id(), 8);
    }

    #[test]
    fn debug_output_never_shows_the_cookie() {
        let login = Login {
            cookie: "SAPISID=secret-value".into(),
            page: Some("12345".into()),
            session_index: None,
        };
        let sessions = Sessions::from_legacy(login, None);
        let shown = format!("{sessions:?}");
        assert!(shown.contains("12345") && !shown.contains("secret-value"));
    }

    #[test]
    fn finds_quoted_values() {
        let page = r#"{"SESSION_INDEX":"1","datasyncId":"a||"}"#;
        assert_eq!(quoted(page, "\"SESSION_INDEX\":\""), Some("1"));
        assert_eq!(quoted(page, "\"datasyncId\":\""), Some("a||"));
        assert_eq!(quoted(page, "\"missing\":\""), None);
    }

    #[test]
    fn auth_headers_match_across_clients() {
        let login = Login {
            cookie: "SAPISID=secret".into(),
            page: Some("12345".into()),
            session_index: None,
        };
        let origin = "https://music.youtube.com";
        let headers: Vec<(&str, String)> = login
            .auth_headers(origin)
            .map(|(k, v)| (k, v.into_owned()))
            .collect();
        assert_eq!(headers.len(), 3);
        assert_eq!(headers[0], ("cookie", "SAPISID=secret".into()));
        assert_eq!(headers[1].0, "Authorization");
        assert!(headers[1].1.starts_with("SAPISIDHASH "));
        assert_eq!(headers[2], ("X-Goog-AuthUser", "0".into()));
        assert!(
            !headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("x-goog-pageid"))
        );

        let api_req = login
            .sign(crate::http::client().get(origin), origin)
            .build()
            .unwrap();
        let upload_req = login
            .sign(crate::http::upload_client().get(origin), origin)
            .build()
            .unwrap();
        for name in ["cookie", "x-goog-authuser"] {
            assert_eq!(api_req.headers().get(name), upload_req.headers().get(name));
        }
        assert!(!api_req.headers().contains_key("x-goog-pageid"));
        assert!(!upload_req.headers().contains_key("x-goog-pageid"));
        assert!(api_req.headers().contains_key("authorization"));
        assert!(upload_req.headers().contains_key("authorization"));
    }

    #[test]
    fn fast_scans_essential_cookies_and_caches_sapisidhash_per_second() {
        assert!(has_essential_cookie("SID=abc; Domain=.youtube.com"));
        assert!(has_essential_cookie("__Secure-1PSIDTS=xyz; Path=/"));
        assert!(!has_essential_cookie("YSC=track; Path=/"));
        assert!(!has_essential_cookie("PREF=f4=1; Domain=.youtube.com"));
        assert!(!has_essential_cookie("malformed-no-equals"));

        let cookie = "SAPISID=secret";
        let origin = "https://music.youtube.com";
        let first = cached_authorization(cookie, origin, 1_700_000_000).unwrap();
        let second = cached_authorization(cookie, origin, 1_700_000_000).unwrap();
        assert_eq!(first, second);
        let next_sec = cached_authorization(cookie, origin, 1_700_000_001).unwrap();
        assert_ne!(first, next_sec);
    }
}
