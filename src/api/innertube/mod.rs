//! YouTube Music's InnerTube API, asked as its web player asks it.

mod auth;
pub mod masks;
mod version;

use std::{
    borrow::Cow,
    cell::Cell,
    sync::{
        Arc, Mutex, PoisonError, RwLock,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use reqwest::header::{CONTENT_ENCODING, CONTENT_TYPE, COOKIE, HeaderMap, SET_COOKIE, USER_AGENT};
use serde_json::{Value, json};

use auth::Store;
pub use auth::{ActiveSnapshot, answered_signed_out, logged_in, prune_cookies};
pub(in crate::api) use auth::{Login, is_page_id};
pub(in crate::api) use version::seed as seed_version;

use super::{Account, SignedInAccount};
use crate::{http::FetchError, i18n, streams::premium::WEB_USER_AGENT};

/// Language and region sent in InnerTube's client context.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct ContentLocale {
    pub language: Option<Cow<'static, str>>,
    pub region: Option<Cow<'static, str>>,
}

impl ContentLocale {
    /// Strict English with no region override, for stream/tracking/date endpoints.
    pub const ENGLISH: Self = Self {
        language: Some(Cow::Borrowed("en")),
        region: None,
    };

    pub fn new(language: Option<String>, region: Option<String>) -> Self {
        Self {
            language: language.map(Cow::Owned),
            region: region.map(Cow::Owned),
        }
    }

    /// Valid YouTube `hl` code, falling back to the app language.
    pub fn hl(&self) -> &str {
        match self
            .language
            .as_deref()
            .filter(|code| i18n::is_valid_content_language(code))
        {
            Some(code) => code,
            None => i18n::youtube_language(),
        }
    }

    /// Valid ISO-3166-1 alpha-2 `gl` code, or none for automatic IP region.
    pub fn gl(&self) -> Option<&str> {
        self.region
            .as_deref()
            .filter(|code| i18n::is_valid_content_region(code))
    }
}

/// A web client YouTube answers pages to.
#[derive(Clone, Copy)]
pub struct Client {
    pub(crate) name: &'static str,
    pub(crate) id: &'static str,
    /// The built-in one; requests send `version()`.
    version: &'static str,
    pub(crate) origin: &'static str,
}

impl Client {
    /// `WEB_REMIX`'s is kept current from music.youtube.com, the rest are as built.
    pub(crate) fn version(self) -> &'static str {
        if self.id == REMIX.id {
            version::current()
        } else {
            self.version
        }
    }
}

/// YouTube Music's own, as of November 2026.
pub const REMIX: Client = Client {
    name: "WEB_REMIX",
    id: "67",
    version: "1.20261110.04.00",
    origin: "https://music.youtube.com",
};

/// YouTube's website, whose guide holds the account's current picture.
pub const WEB: Client = Client {
    name: "WEB",
    id: "1",
    version: "2.20261112.10.00",
    origin: "https://www.youtube.com",
};

/// YouTube Studio's, which skips PO tokens for Premium accounts.
pub const CREATOR: Client = Client {
    name: "WEB_CREATOR",
    id: "62",
    version: "1.20260708.06.00",
    origin: "https://www.youtube.com",
};

const RETRIES: u32 = 2;
/// Far past the largest browse answer, so a hostile one can't fill the memory.
const BODY_LIMIT: usize = 16 << 20;
/// Caps 403 error reads to a small slice; other non-2xx bodies are dropped unread.
const ERROR_BODY_LIMIT: usize = 64 * 1024;
/// Maximum `Retry-After` delay honoured inline before failing fast.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(5);

tokio::task_local! {
    /// Tracks whether a request inside `Query::as_user` failed offline.
    static AS_USER_OFFLINE: Cell<bool>;
}

#[derive(Debug, Clone)]
pub enum Error {
    /// YouTube answered with an error status, and its message.
    Status(u16, String),
    Failed(FetchError),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Status(code, msg) if msg.is_empty() => write!(f, "YouTube answered {code}"),
            Error::Status(code, msg) => write!(f, "YouTube answered {code}: {msg}"),
            Error::Failed(e) => f.write_str(e.text()),
        }
    }
}

impl From<FetchError> for Error {
    fn from(error: FetchError) -> Self {
        Error::Failed(error)
    }
}

impl From<Error> for FetchError {
    fn from(error: Error) -> Self {
        match error {
            Error::Failed(e) => e,
            status @ Error::Status(..) => Self::from(status.to_string()),
        }
    }
}

impl Error {
    fn request(e: reqwest::Error) -> Self {
        Error::Failed(e.into())
    }

    /// A 403 not for want of permission, which YouTube gives in runs and then
    /// answers moments later.
    fn stray_refusal(&self) -> bool {
        matches!(self, Error::Status(403, msg) if !msg.to_ascii_lowercase().contains("permission"))
    }

    fn retries(&self) -> bool {
        matches!(self, Error::Status(code, _) if *code >= 500 || *code == 429)
            || self.stray_refusal()
    }
}

/// Signed-in requests refused in a row, and until when the rest wait, as
/// refusals come in runs.
#[derive(Default)]
struct Refusals {
    run: u32,
    paused_until: Option<Instant>,
}

/// Refusals in a row before signed-in requests pause.
const REFUSAL_RUN: u32 = 6;

/// 5 s at `REFUSAL_RUN` refusals in a row, doubling up to 40 s.
fn refusal_pause(run: u32) -> Option<Duration> {
    (run >= REFUSAL_RUN).then(|| Duration::from_secs(5 << (run - REFUSAL_RUN).min(3)))
}

#[derive(Default)]
struct VisitorState {
    id: Option<String>,
    /// Bumped on sign-in, sign-out or forget so stale responses can't re-seed it.
    generation: u64,
}

struct Inner {
    store: Store,
    refusals: Mutex<Refusals>,
    /// Woken by a signed-in request answered as signed out.
    signed_out: tokio::sync::Notify,
    visitor: Mutex<VisitorState>,
    /// Serialises `visitor.txt` writes and deletes off the async threads.
    visitor_io: Mutex<()>,
    locale: RwLock<ContentLocale>,
    /// Held while fetching a visitor ID, so callers together share one; holds
    /// its error for those that waited.
    fetching: tokio::sync::Mutex<Option<Error>>,
    fetches: AtomicU32,
}

#[derive(Clone)]
pub struct InnerTube(Arc<Inner>);

impl InnerTube {
    /// Keeps its sign-in in `dir`.
    pub fn new(dir: &std::path::Path) -> Self {
        Self(Arc::new(Inner {
            store: Store::load(dir),
            refusals: Mutex::default(),
            signed_out: tokio::sync::Notify::new(),
            visitor: Mutex::default(),
            visitor_io: Mutex::default(),
            locale: RwLock::default(),
            fetching: tokio::sync::Mutex::default(),
            fetches: AtomicU32::default(),
        }))
    }

    pub fn current_locale(&self) -> ContentLocale {
        self.0
            .locale
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Updates the default content locale.
    pub fn set_locale(&self, locale: ContentLocale) {
        *self
            .0
            .locale
            .write()
            .unwrap_or_else(PoisonError::into_inner) = locale;
    }

    /// Requests sent signed out.
    pub fn query(&self) -> Query {
        Query {
            tube: self.clone(),
            signed_in: false,
            field_mask: None,
            locale: None,
            retries: RETRIES,
            needs_visitor: true,
            watches_session: true,
            pin: None,
        }
    }

    pub fn has_login(&self) -> bool {
        self.0.store.has_login()
    }

    pub fn cookie(&self) -> Option<String> {
        self.0.store.get().map(|login| login.cookie.clone())
    }

    pub(in crate::api) fn login(&self) -> Option<Arc<Login>> {
        self.0.store.get()
    }

    /// The login held now, or `was` renewed while it's still the account held.
    pub(in crate::api) fn pin(&self, was: Option<&Pin>) -> Pin {
        match was {
            Some(Pin(was)) => Pin(was.as_ref().map(|login| self.signing_as(login).0)),
            None => Pin(self.login()),
        }
    }

    /// The stored login while it's `pin`'s account, so with renewed cookies;
    /// otherwise `pin` as it was. True for the stored one.
    fn signing_as(&self, pin: &Arc<Login>) -> (Arc<Login>, bool) {
        match self.login().filter(|held| held.same_account(pin)) {
            Some(held) => (held, true),
            None => (Arc::clone(pin), false),
        }
    }

    pub fn is_primary(&self) -> bool {
        self.0.store.is_primary()
    }

    pub fn is_brand_channel(&self) -> bool {
        self.0.store.is_brand_channel()
    }

    pub fn store_revision(&self) -> u64 {
        self.0.store.revision()
    }

    pub fn active_id(&self) -> Option<u64> {
        self.0.store.active_id()
    }

    pub fn active_account(&self) -> Option<Account> {
        self.0.store.active_account()
    }

    pub fn active_identity(&self) -> Option<(u64, Option<String>)> {
        self.0.store.active_identity()
    }

    pub(in crate::api) fn active_snapshot(&self) -> Option<auth::ActiveSnapshot<Pin>> {
        let (id, page, account, login) = self.0.store.active_snapshot()?;
        Some((id, page, account, Pin(Some(login))))
    }

    pub fn accounts(&self) -> Vec<SignedInAccount> {
        self.0.store.accounts()
    }

    /// Signs in with a `Cookie` header's value or a Netscape cookie file,
    /// saving it on the blocking pool.
    pub async fn sign_in(&self, cookie: &str) -> Result<(), Error> {
        let cookie = auth::cookie_header(cookie)?;
        let login = auth::session(cookie)
            .await?
            .ok_or_else(|| Error::Failed("the cookies don't sign in to YouTube".into()))?;
        let tube = self.clone();
        tokio::task::spawn_blocking(move || {
            tube.0.store.add(login);
            tube.clear_visitor_blocking();
        })
        .await
        .map_err(|_| Error::Failed("could not keep the sign-in".into()))
    }

    /// Signs out of `id` should it still be active, returning the new revision.
    pub async fn sign_out_id(&self, id: u64) -> Option<u64> {
        let tube = self.clone();
        tokio::task::spawn_blocking(move || {
            let rev = tube.0.store.remove_matching(id)?;
            tube.clear_visitor_blocking();
            Some(rev)
        })
        .await
        .ok()
        .flatten()
    }

    pub async fn activate(&self, id: u64) -> bool {
        let tube = self.clone();
        tokio::task::spawn_blocking(move || {
            if !tube.0.store.activate(id) {
                return false;
            }
            tube.clear_visitor_blocking();
            true
        })
        .await
        .unwrap_or(false)
    }

    pub async fn remove_inactive(&self, id: u64) -> bool {
        let tube = self.clone();
        tokio::task::spawn_blocking(move || tube.0.store.remove_inactive(id))
            .await
            .unwrap_or(false)
    }

    pub async fn choose_page(&self, for_id: u64, page: Option<String>) -> bool {
        let tube = self.clone();
        tokio::task::spawn_blocking(move || {
            if !tube.0.store.choose_page(for_id, page) {
                return false;
            }
            tube.clear_visitor_blocking();
            true
        })
        .await
        .unwrap_or(false)
    }

    pub fn remember_account(&self, account: Account, for_id: u64, for_page: Option<&str>) {
        self.0.store.remember(account, for_id, for_page);
    }

    pub fn note_renewal(&self, sent: &str) -> bool {
        self.0.store.note_renewal(sent)
    }

    pub fn renewal_due(&self, every: Duration) -> Duration {
        self.0.store.renewal_due(every)
    }

    /// Takes in the `Set-Cookie`s of `headers`, answered to a request that sent `sent`.
    pub fn take_cookies(&self, sent: &str, headers: &HeaderMap) -> bool {
        // Only lock the store for an answer that sets any.
        headers.contains_key(SET_COOKIE)
            && self.0.store.take_cookies(
                sent,
                headers
                    .get_all(SET_COOKIE)
                    .iter()
                    .filter_map(|v| v.to_str().ok()),
            )
    }

    pub fn save(&self) {
        self.0.store.save();
    }

    /// Waits for a signed-in request answered as signed out; one while nothing
    /// waits wakes the next wait.
    pub async fn signed_out(&self) {
        self.0.signed_out.notified().await;
    }

    /// Seeds the kept visitor ID at launch from disk, skipping a serial fetch.
    pub fn seed_visitor(&self, id: String) {
        if !usable_visitor(&id) {
            return;
        }
        let mut state = self
            .0
            .visitor
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.id.get_or_insert(id);
    }

    /// Drops the kept visitor ID and bumps its generation on account switches.
    fn clear_visitor_memory(&self) {
        let mut state = self
            .0
            .visitor
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.id = None;
        state.generation = state.generation.wrapping_add(1);
    }

    /// Also removes `visitor.txt`, so call it on the blocking pool.
    fn clear_visitor_blocking(&self) {
        self.clear_visitor_memory();
        self.remove_visitor_if_empty(crate::settings::remove_visitor);
    }

    /// Current cached visitor ID and its generation, without hitting the network.
    pub(in crate::api) fn cached_visitor(&self) -> (Option<String>, u64) {
        let state = self
            .0
            .visitor
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        (state.id.clone(), state.generation)
    }

    /// Keeps a visitor ID harvested from a response when none is held and generation matches.
    fn adopt_visitor(&self, id: &str, expected_generation: u64) -> bool {
        if !usable_visitor(id) {
            return false;
        }
        let mut state = self
            .0
            .visitor
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.id.is_none() && state.generation == expected_generation {
            state.id = Some(id.to_owned());
            true
        } else {
            false
        }
    }

    /// Runs `write` under the visitor I/O lock only if `generation` is still current.
    fn write_visitor_if_current(&self, id: &str, generation: u64, write: impl FnOnce(&str)) {
        let _io = self
            .0
            .visitor_io
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let state = self
            .0
            .visitor
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let current = state.generation == generation && state.id.as_deref() == Some(id);
        drop(state);
        if current {
            write(id);
        }
    }

    /// Runs `remove` under the visitor I/O lock if no newer visitor ID has been kept since.
    fn remove_visitor_if_empty(&self, remove: impl FnOnce()) {
        let _io = self
            .0
            .visitor_io
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let empty = self
            .0
            .visitor
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .id
            .is_none();
        if empty {
            remove();
        }
    }

    /// Saves `visitor.txt` off the async worker while its generation still matches.
    fn save_visitor_async(&self, id: String, generation: u64) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let tube = self.clone();
        rt.spawn_blocking(move || {
            tube.write_visitor_if_current(&id, generation, crate::settings::save_visitor);
        });
    }

    /// Removes `visitor.txt` off the async worker while no replacement ID is held.
    fn remove_visitor_async(&self) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let tube = self.clone();
        rt.spawn_blocking(move || {
            tube.remove_visitor_if_empty(crate::settings::remove_visitor);
        });
    }

    /// The visitor ID requests send, fetched once and kept; with `fresh`, a
    /// new one, kept only if none is.
    pub async fn visitor(&self, fresh: bool) -> Result<String, Error> {
        let kept = || {
            self.0
                .visitor
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .id
                .clone()
        };
        if !fresh && let Some(id) = kept() {
            return Ok(id);
        }
        let seen = self.0.fetches.load(Ordering::Relaxed);
        let mut failure = self.0.fetching.lock().await;
        if !fresh {
            if let Some(id) = kept() {
                return Ok(id);
            }
            // One that waited on a failed fetch fails with it.
            if let Some(e) = &*failure
                && self.0.fetches.load(Ordering::Relaxed) != seen
            {
                return Err(e.clone());
            }
        }
        let generation = self
            .0
            .visitor
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .generation;
        let result = fetch_visitor().await;
        self.0.fetches.fetch_add(1, Ordering::Relaxed);
        *failure = result.as_ref().err().cloned();
        if let Ok(id) = &result {
            let mut state = self
                .0
                .visitor
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if state.generation == generation && state.id.is_none() {
                state.id = Some(id.clone());
                drop(state);
                self.save_visitor_async(id.clone(), generation);
            }
        }
        result
    }

    /// Drops a visitor ID YouTube refused, so the next request fetches another.
    pub fn forget_visitor(&self, id: &str) {
        let mut state = self
            .0
            .visitor
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.id.as_deref() == Some(id) {
            state.id = None;
            state.generation = state.generation.wrapping_add(1);
            drop(state);
            self.remove_visitor_async();
        }
    }

    /// Waits out a pause in signed-in requests, saying whether there was one.
    async fn wait_for_turn(&self) -> bool {
        let until = self
            .0
            .refusals
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .paused_until;
        let wait = until.map_or(Duration::ZERO, |u| {
            u.saturating_duration_since(Instant::now())
        });
        if wait.is_zero() {
            return false;
        }
        tokio::time::sleep(wait).await;
        true
    }

    fn answered(&self, refused: bool) {
        let mut refusals = self
            .0
            .refusals
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        refusals.run = if refused {
            refusals.run.saturating_add(1)
        } else {
            0
        };
        let Some(pause) = refusal_pause(refusals.run) else {
            return;
        };
        let until = Instant::now() + pause;
        if refusals.paused_until.is_none_or(|u| u < until) {
            log::warn!("YouTube keeps refusing signed-in requests; pausing them for {pause:?}");
            refusals.paused_until = Some(until);
        }
    }
}

/// How requests are sent: signed in or not, with which locale and retry policy.
#[derive(Clone)]
pub struct Query {
    tube: InnerTube,
    signed_in: bool,
    field_mask: Option<&'static str>,
    locale: Option<ContentLocale>,
    retries: u32,
    needs_visitor: bool,
    watches_session: bool,
    /// Signs in as the pinned account rather than whichever is stored.
    pin: Option<Pin>,
}

/// A sign-in as it was, so an edit made under it finishes under that account.
#[derive(Clone)]
pub(in crate::api) struct Pin(Option<Arc<Login>>);

impl Pin {
    pub(in crate::api) fn login(&self) -> Option<&Arc<Login>> {
        self.0.as_ref()
    }
}

impl Query {
    /// Sends the sign-in cookie, should there be one.
    pub fn signed_in(mut self) -> Self {
        self.signed_in = match &self.pin {
            Some(Pin(login)) => login.is_some(),
            None => self.tube.has_login(),
        };
        self
    }

    pub(in crate::api) fn signing_in_as(mut self, pin: Option<Pin>) -> Self {
        self.pin = pin;
        self
    }

    /// The login to sign with, and whether it's the one stored.
    fn login(&self) -> Option<(Arc<Login>, bool)> {
        if !self.signed_in {
            return None;
        }
        match &self.pin {
            Some(Pin(pin)) => pin.as_ref().map(|pin| self.tube.signing_as(pin)),
            None => self.tube.login().map(|login| (login, true)),
        }
    }

    pub fn is_signed_in(&self) -> bool {
        self.signed_in
    }

    /// `fetch` as the account sees it, then signed out should that fail, so
    /// public pages still open on a stale cookie. Propagates offline errors immediately.
    pub async fn as_user<T, F>(&self, fetch: impl Fn(Query) -> F) -> Result<T, String>
    where
        F: Future<Output = Result<T, String>>,
    {
        let user = self.clone().signed_in();
        let (result, offline) = AS_USER_OFFLINE
            .scope(Cell::new(false), async {
                let res = fetch(user.clone()).await;
                let offline = AS_USER_OFFLINE.with(Cell::get);
                (res, offline)
            })
            .await;
        match result {
            Err(e) if user.signed_in && !offline => fetch(Query {
                signed_in: false,
                ..user
            })
            .await
            .map_err(|_| e),
            result => result,
        }
    }

    /// Asks YouTube to answer with these fields alone, a fraction of the whole.
    pub fn field_mask(mut self, mask: &'static str) -> Self {
        self.field_mask = Some(mask);
        self
    }

    /// Overrides the content language and region for this request.
    pub fn locale(mut self, locale: ContentLocale) -> Self {
        self.locale = Some(locale);
        self
    }

    /// Sends once without retrying transient errors.
    pub fn no_retries(mut self) -> Self {
        self.retries = 0;
        self
    }

    /// Lets the request omit `visitorData` if none is held and harvest it from the reply.
    pub fn without_visitor(mut self) -> Self {
        self.needs_visitor = false;
        self
    }

    /// Skips sign-out alerts and refusal pauses while still taking renewed cookies.
    pub fn no_session_watch(mut self) -> Self {
        self.watches_session = false;
        self
    }

    /// The effective locale this query will send.
    pub fn resolved_locale(&self) -> ContentLocale {
        self.locale
            .clone()
            .unwrap_or_else(|| self.tube.current_locale())
    }

    /// Fixes today's locale, so a change mid-flight can't ask in one and parse in another.
    pub fn pinned(&self) -> Self {
        self.clone().locale(self.resolved_locale())
    }

    /// The effective YouTube `hl` code for parsing this query's response.
    pub fn hl(&self) -> String {
        self.resolved_locale().hl().to_owned()
    }

    pub async fn browse(&self, id: &str, params: Option<&str>) -> Result<String, Error> {
        self.browse_with_form(id, params, None).await
    }

    /// Browse with optional `params` and `formData`, harvesting visitor data if missing.
    pub async fn browse_with_form(
        &self,
        id: &str,
        params: Option<&str>,
        form_data: Option<Value>,
    ) -> Result<String, Error> {
        let mut body = json!({ "browseId": id });
        if let Some(params) = params {
            body["params"] = params.into();
        }
        if let Some(form) = form_data {
            body["formData"] = form;
        }
        self.clone().without_visitor().post("browse", body).await
    }

    /// A list's next part, from `endpoint`, `browse` or `search`.
    pub async fn continuation(&self, endpoint: &str, token: &str) -> Result<String, Error> {
        self.clone()
            .without_visitor()
            .post(endpoint, json!({ "continuation": token }))
            .await
    }

    pub async fn post(&self, endpoint: &str, body: Value) -> Result<String, Error> {
        self.post_as(REMIX, endpoint, body).await
    }

    fn client_context(&self, client: Client, visitor: Option<&str>) -> Value {
        let locale = self.resolved_locale();
        let mut client_ctx = json!({
            "clientName": client.name,
            "clientVersion": client.version(),
            "hl": locale.hl(),
        });
        if let Some(gl) = locale.gl() {
            client_ctx["gl"] = gl.into();
        }
        if let Some(visitor) = visitor {
            client_ctx["visitorData"] = visitor.into();
        }
        client_ctx
    }

    pub async fn post_as(
        &self,
        client: Client,
        endpoint: &str,
        mut body: Value,
    ) -> Result<String, Error> {
        // Signed-in calls already carry cookies, so don't stall on a serial visitor fetch.
        let mut current_login = if self.signed_in { self.login() } else { None };
        let (visitor, visitor_gen) = if self.needs_visitor && !self.signed_in {
            (Some(self.tube.visitor(false).await?), None)
        } else if current_login.as_ref().is_none_or(|(_, stored)| *stored) {
            let (id, generation) = self.tube.cached_visitor();
            (id, Some(generation))
        } else {
            // Another account's now, so neither sends nor takes its visitor.
            (None, None)
        };
        let client_ctx = self.client_context(client, visitor.as_deref());
        let mut built: Option<EncodedBody> = None;
        let mut attempt = 0;
        loop {
            let active = match current_login.take() {
                Some(login) => Some(login),
                None if self.signed_in && attempt > 0 => self.login(),
                None => None,
            };
            // A pinned login no longer stored leaves the current account's watch alone.
            let watched =
                self.watches_session && active.as_ref().is_some_and(|(_, stored)| *stored);
            let paused = watched && self.tube.wait_for_turn().await;
            // Re-read after a refusal pause so renewed cookies or channel changes take effect.
            let login = if paused {
                self.login().map(|(login, _)| login)
            } else {
                active.map(|(login, _)| login)
            };
            let page = effective_page(endpoint, login.as_deref());
            if built
                .as_ref()
                .is_none_or(|encoded| encoded.page.as_deref() != page)
            {
                build_request_body(&mut body, &client_ctx, endpoint, login.as_deref());
                let (payload, gzipped) = encode_payload(&body);
                built = Some(EncodedBody {
                    page: page.map(str::to_owned),
                    payload,
                    gzipped,
                });
            }
            let encoded = built.as_ref().expect("payload built before send");
            let result = self
                .send(
                    client,
                    endpoint,
                    visitor.as_deref(),
                    encoded.payload.clone(),
                    encoded.gzipped,
                    login.as_deref(),
                )
                .await;
            if result.is_ok() && client.id == REMIX.id {
                version::check_if_due();
            }
            let refused = matches!(&result, Err((e, _)) if e.stray_refusal());
            if watched && !matches!(result, Err((Error::Failed(_), _))) {
                self.tube.answered(refused);
            }
            if let Ok(text) = &result {
                if login.is_some() && answered_signed_out(text) {
                    if watched {
                        log::warn!("YouTube answered a signed-in request as signed out");
                        self.tube.0.signed_out.notify_one();
                    }
                } else if visitor.is_none()
                    && let Some(generation) = visitor_gen
                    && let Some(harvested) = extract_visitor(text)
                    && self.tube.adopt_visitor(&harvested, generation)
                {
                    self.tube.save_visitor_async(harvested, generation);
                }
            }
            let (err, retry_after) = match result {
                Ok(text) => return Ok(text),
                Err(pair) => pair,
            };
            if matches!(&err, Error::Failed(fe) if fe.offline) {
                let _ = AS_USER_OFFLINE.try_with(|flag| flag.set(true));
            }
            // Refused again after a pause: fail rather than hold the caller through another.
            let again = err.retries() && !(paused && refused);
            let Some(delay) = retry_delay(again, attempt, self.retries, retry_after) else {
                return Err(err);
            };
            tokio::time::sleep(delay).await;
            attempt += 1;
        }
    }

    async fn send(
        &self,
        client: Client,
        endpoint: &str,
        visitor: Option<&str>,
        body: Bytes,
        gzipped: bool,
        login: Option<&Login>,
    ) -> Result<String, (Error, Option<Duration>)> {
        let mut request = request(client, endpoint)
            .header("X-Origin", client.origin)
            .header("X-YouTube-Client-Name", client.id)
            .header("X-YouTube-Client-Version", client.version())
            .body(body);
        if gzipped {
            request = request.header(CONTENT_ENCODING, "gzip");
        }
        if let Some(visitor) = visitor {
            request = request.header("X-Goog-Visitor-Id", visitor);
        }
        if let Some(mask) = self.field_mask {
            let mask = effective_field_mask(mask, login.is_none() && visitor.is_none());
            request = request.header("X-Goog-FieldMask", mask.as_ref());
        }
        if let Some(login) = login {
            request = login.sign(request, client.origin);
        }
        let response = request
            .send()
            .await
            .map_err(|e| (Error::request(e), None))?;
        // Only youtube.com sets its cookies, whatever a redirect reached.
        if let Some(login) = login
            && crate::http::within(response.url(), &["youtube.com"])
        {
            self.tube.take_cookies(&login.cookie, response.headers());
        }
        let status = response.status();
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(crate::http::parse_retry_after);
        if status.is_success() {
            let text = crate::http::read_text(response, BODY_LIMIT)
                .await
                .map_err(|e| (Error::from(e), None))?;
            Ok(text)
        } else if status == reqwest::StatusCode::FORBIDDEN {
            let text = crate::http::read_text(response, ERROR_BODY_LIMIT)
                .await
                .unwrap_or_default();
            Err((
                Error::Status(status.as_u16(), error_message(&text)),
                retry_after,
            ))
        } else {
            Err((Error::Status(status.as_u16(), String::new()), retry_after))
        }
    }
}

/// Appends `responseContext.visitorData` only for cold signed-out reads without a visitor ID.
fn effective_field_mask(mask: &str, want_visitor: bool) -> Cow<'_, str> {
    if !want_visitor || mask.contains("visitorData") {
        return Cow::Borrowed(mask);
    }
    if let Some((before, after)) = mask.split_once("responseContext.serviceTrackingParams") {
        return Cow::Owned(format!(
            "{before}responseContext(visitorData,serviceTrackingParams){after}"
        ));
    }
    Cow::Owned(format!("responseContext.visitorData,{mask}"))
}

/// Computes the next retry wait, honouring `Retry-After` up to 5 s and failing fast above it.
fn retry_delay(
    again: bool,
    attempt: u32,
    max_retries: u32,
    retry_after: Option<Duration>,
) -> Option<Duration> {
    if !again || attempt >= max_retries {
        return None;
    }
    if let Some(wait) = retry_after {
        return (wait <= MAX_RETRY_AFTER).then_some(wait);
    }
    Some(Duration::from_secs(3u64.pow(attempt)))
}

struct EncodedBody {
    page: Option<String>,
    payload: Bytes,
    gzipped: bool,
}

/// The channel a request asks as: never the player, which refuses brand
/// channels with a 401, nor the list of channels to switch to.
fn effective_page<'a>(endpoint: &str, login: Option<&'a Login>) -> Option<&'a str> {
    if matches!(endpoint, "player" | "account/accounts_list") {
        return None;
    }
    login.and_then(|login| login.page.as_deref())
}

fn build_request_body(body: &mut Value, client_ctx: &Value, endpoint: &str, login: Option<&Login>) {
    let mut context = json!({ "client": client_ctx });
    if let Some(page) = effective_page(endpoint, login) {
        context["user"] = json!({ "onBehalfOfUser": page });
    }
    body["context"] = context;
}

fn encode_payload(body: &Value) -> (Bytes, bool) {
    let raw = body.to_string();
    match crate::http::gzip_body(raw.as_bytes()) {
        Some(gz) => (Bytes::from(gz), true),
        None => (Bytes::from(raw.into_bytes()), false),
    }
}

/// A post to `endpoint` with the headers every request carries.
fn request(client: Client, endpoint: &str) -> reqwest::RequestBuilder {
    crate::http::client()
        .post(format!(
            "{}/youtubei/v1/{endpoint}?prettyPrint=false",
            client.origin
        ))
        .header(USER_AGENT, WEB_USER_AGENT)
        .header(CONTENT_TYPE, "application/json")
        .header("Origin", client.origin)
}

/// The message of an error answer, as `{"error":{"message":..}}`.
fn error_message(text: &str) -> String {
    #[derive(serde::Deserialize)]
    struct Answer {
        error: Message,
    }
    #[derive(serde::Deserialize)]
    struct Message {
        message: String,
    }
    serde_json::from_str::<Answer>(text).map_or_else(|_| String::new(), |a| a.error.message)
}

/// Sent as a header with every request, so it must be one.
fn usable_visitor(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-%=".contains(&b))
}

/// Pulls a quoted `"visitorData"` value straight from JSON or HTML without parsing it.
fn extract_visitor(text: &str) -> Option<String> {
    auth::quoted(text, "\"visitorData\":\"")
        .filter(|id| usable_visitor(id))
        .map(str::to_owned)
}

/// From the small `visitor_id` answer, or YouTube's home page should it come
/// in another shape; never after a refusal, as the page would be refused too
/// and repeated loads lead to google.com/sorry.
async fn fetch_visitor() -> Result<String, Error> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Answer {
        response_context: Context,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Context {
        visitor_data: String,
    }
    let body = json!({ "context": { "client": {
        "clientName": REMIX.name,
        "clientVersion": REMIX.version(),
    }}});
    let response = request(REMIX, "visitor_id")
        .header(COOKIE, "SOCS=CAISAiAD")
        .header("X-Goog-FieldMask", "responseContext.visitorData")
        .body(body.to_string())
        .send()
        .await
        .map_err(Error::request)?;
    let status = response.status();
    if !status.is_success() {
        return Err(Error::Status(
            status.as_u16(),
            "the visitor ID was refused".into(),
        ));
    }
    let text = crate::http::read_text(response, BODY_LIMIT).await?;
    if let Ok(answer) = serde_json::from_str::<Answer>(&text)
        && usable_visitor(&answer.response_context.visitor_data)
    {
        return Ok(answer.response_context.visitor_data);
    }
    log::warn!("the visitor_id endpoint answered in another shape; trying the home page");
    let response = home_page()
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(Error::request)?;
    let (mut found_version, mut found_visitor) = (None, None);
    let read = scan_page(response, version::PAGE_LIMIT, SCAN_OVERLAP, |text| {
        if found_version.is_none() {
            found_version = version::find(text.as_bytes()).map(str::to_owned);
        }
        if found_visitor.is_none() {
            found_visitor = extract_visitor(text);
        }
        found_version.is_some() && found_visitor.is_some()
    })
    .await;
    version::learn(found_version.as_deref());
    match (found_visitor, read) {
        (Some(visitor), _) => Ok(visitor),
        (None, Err(e)) => Err(Error::request(e)),
        (None, Ok(())) => Err(Error::Failed("YouTube gave no visitor ID".into())),
    }
}

/// Far longer than any key and quoted value read off a page.
const SCAN_OVERLAP: usize = 1 << 10;

/// Reads a page a stretch at a time until `scan` has what it needs, the page ends or
/// more than `limit` bytes are in, so the rest of the page is never downloaded.
async fn scan_page(
    mut response: reqwest::Response,
    limit: usize,
    overlap: usize,
    mut scan: impl FnMut(&str) -> bool,
) -> reqwest::Result<()> {
    let mut window = Vec::new();
    let mut read = 0;
    while let Some(chunk) = response.chunk().await? {
        read += chunk.len();
        if scan_chunk(&mut window, &chunk, overlap, &mut scan) || read > limit {
            break;
        }
    }
    Ok(())
}

/// Hands `scan` the new chunk after the last `overlap` bytes before it, so a key and
/// value split across chunks are still seen whole, then keeps only that tail again.
fn scan_chunk(
    window: &mut Vec<u8>,
    chunk: &[u8],
    overlap: usize,
    scan: &mut impl FnMut(&str) -> bool,
) -> bool {
    window.extend_from_slice(chunk);
    // A cut can split a character, but never one in the keys and values read, all ASCII.
    let done = scan(&String::from_utf8_lossy(window));
    window.drain(..window.len().saturating_sub(overlap));
    done
}

/// YouTube Music's home page, signed out.
fn home_page() -> reqwest::RequestBuilder {
    crate::http::client()
        .get(format!("{}/", REMIX.origin))
        .header(USER_AGENT, WEB_USER_AGENT)
        // A dismissed consent banner's, so Europe gets the page.
        .header(COOKIE, "SOCS=CAISAiAD")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pauses_only_after_a_run_of_refusals() {
        assert_eq!(
            refusal_pause(REFUSAL_RUN - 1),
            None,
            "stray ones only retry"
        );
        assert_eq!(refusal_pause(REFUSAL_RUN), Some(Duration::from_secs(5)));
        assert_eq!(
            refusal_pause(REFUSAL_RUN + 1),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            refusal_pause(u32::MAX),
            Some(Duration::from_secs(40)),
            "capped"
        );
    }

    #[test]
    fn retries_refusals_not_for_want_of_permission() {
        let status = |code, msg: &str| Error::Status(code, msg.to_owned());
        assert!(status(403, "").retries());
        assert!(status(403, "Request refused").stray_refusal());
        let denied = status(403, "The caller does not have permission");
        assert!(!denied.retries() && !denied.stray_refusal());
        assert!(!status(404, "").retries());
        assert!(!status(400, "").retries());
        assert!(status(503, "").retries() && status(429, "").retries());
        assert!(!Error::Failed("offline".into()).retries());
    }

    #[test]
    fn reads_error_messages() {
        let answer = r#"{"error":{"code":403,"message":"The caller does not have permission","status":"PERMISSION_DENIED"}}"#;
        assert_eq!(error_message(answer), "The caller does not have permission");
        assert_eq!(error_message("<html>"), "");
    }

    #[test]
    fn takes_only_header_safe_visitor_ids() {
        assert!(usable_visitor("CgtZbW9fVm5kZDRrNCiA%3D%3D"));
        assert!(!usable_visitor(""));
        assert!(!usable_visitor("a\r\nb"));
    }

    #[test]
    fn harvests_visitor_id_with_generation_guard() {
        let dir = std::env::temp_dir().join(format!("lily-visitor-gen-{}", std::process::id()));
        let tube = InnerTube::new(&dir);
        let (initial, gen0) = tube.cached_visitor();
        assert_eq!(initial, None);
        assert!(!tube.adopt_visitor("bad\r\nid", gen0));
        assert!(tube.adopt_visitor("harvested_1", gen0));
        assert_eq!(tube.cached_visitor().0.as_deref(), Some("harvested_1"));
        assert!(
            !tube.adopt_visitor("harvested_2", gen0),
            "keeps the first valid ID"
        );

        tube.clear_visitor_memory();
        let (after_clear, gen1) = tube.cached_visitor();
        assert_eq!(after_clear, None);
        assert_ne!(gen0, gen1);
        assert!(
            !tube.adopt_visitor("stale_id", gen0),
            "earlier generation ignored"
        );
        assert!(tube.adopt_visitor("fresh_id", gen1));
        assert_eq!(tube.cached_visitor().0.as_deref(), Some("fresh_id"));

        tube.forget_visitor("fresh_id");
        assert_eq!(tube.cached_visitor().0, None);
        assert!(!tube.adopt_visitor("stale_again", gen1));
    }

    #[test]
    fn visitor_disk_persistence_honours_generation_and_forget() {
        let dir = std::env::temp_dir().join(format!("lily-visitor-disk-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("visitor.txt");
        let write = |id: &str| std::fs::write(&file, id).unwrap();
        let remove = || {
            let _ = std::fs::remove_file(&file);
        };

        let tube = InnerTube::new(&dir);
        let (_, gen0) = tube.cached_visitor();
        assert!(tube.adopt_visitor("visitor_a", gen0));
        tube.write_visitor_if_current("visitor_a", gen0, write);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "visitor_a");

        // Signing out / clearing bumps the generation so a late write can't resurrect it.
        tube.clear_visitor_memory();
        tube.remove_visitor_if_empty(remove);
        assert!(!file.exists());
        tube.write_visitor_if_current("visitor_a", gen0, write);
        assert!(
            !file.exists(),
            "stale generation must not resurrect visitor.txt"
        );

        // Forgetting a refused visitor removes it from disk too.
        let (_, gen1) = tube.cached_visitor();
        assert!(tube.adopt_visitor("visitor_b", gen1));
        tube.write_visitor_if_current("visitor_b", gen1, write);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "visitor_b");
        tube.forget_visitor("visitor_b");
        tube.remove_visitor_if_empty(remove);
        assert!(!file.exists());

        // A queued remove must not wipe out a replacement ID adopted since.
        let (_, gen2) = tube.cached_visitor();
        assert!(tube.adopt_visitor("visitor_c", gen2));
        tube.write_visitor_if_current("visitor_c", gen2, write);
        tube.remove_visitor_if_empty(remove);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "visitor_c");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extracts_visitor_from_response_context() {
        let ok = r#"{"responseContext":{"visitorData":"CgtZbW9f%3D%3D"},"contents":{}}"#;
        assert_eq!(extract_visitor(ok).as_deref(), Some("CgtZbW9f%3D%3D"));
        // Leading scan skips parsing the rest of the body.
        let truncated =
            r#"{"responseContext":{"visitorData":"CgtAbc_1-2%3D"},"contents":{not json"#;
        assert_eq!(extract_visitor(truncated).as_deref(), Some("CgtAbc_1-2%3D"));
        let html = r#"<script>ytcfg.set({"visitorData":"CgtHtml99%3D"});</script>"#;
        assert_eq!(extract_visitor(html).as_deref(), Some("CgtHtml99%3D"));
        let bad = r#"{"responseContext":{"visitorData":"a\r\nb"}}"#;
        assert_eq!(extract_visitor(bad), None);
        let empty = r#"{"responseContext":{"visitorData":""}}"#;
        assert_eq!(extract_visitor(empty), None);
        assert_eq!(extract_visitor("{}"), None);
    }

    #[test]
    fn scans_keys_split_across_chunks() {
        let page = r#"<head>é<script>ytcfg.set({"visitorData":"CgtHtml99%3D"});</script>"#;
        for cut in 1..page.len() {
            let (mut window, mut found) = (Vec::new(), None);
            let mut scan = |text: &str| {
                found = extract_visitor(text);
                found.is_some()
            };
            let (head, tail) = page.as_bytes().split_at(cut);
            let done = scan_chunk(&mut window, head, 32, &mut scan)
                || scan_chunk(&mut window, tail, 32, &mut scan);
            assert!(done && window.len() <= 32, "cut at {cut}");
            assert_eq!(found.as_deref(), Some("CgtHtml99%3D"), "cut at {cut}");
        }
    }

    #[test]
    fn content_locale_validates_hl_and_gl() {
        assert_eq!(ContentLocale::ENGLISH.hl(), "en");
        assert_eq!(ContentLocale::ENGLISH.gl(), None);
        let ja_jp = ContentLocale::new(Some("ja".into()), Some("JP".into()));
        assert_eq!(ja_jp.hl(), "ja");
        assert_eq!(ja_jp.gl(), Some("JP"));
        let invalid = ContentLocale::new(Some("xx".into()), Some("ZZ".into()));
        assert_eq!(invalid.hl(), i18n::youtube_language());
        assert_eq!(invalid.gl(), None);
        assert_eq!(i18n::youtube_language_for("zh-Hans"), "zh-Hans");
        assert_eq!(i18n::youtube_language_for("es"), "es-419");
        assert!(!i18n::content_language_name("ja").is_empty());
        assert!(!i18n::content_region_name("JP").is_empty());
    }

    #[test]
    fn no_session_watch_disables_watching_without_dropping_flags() {
        let dir = std::env::temp_dir().join(format!("lily-watch-flag-{}", std::process::id()));
        let tube = InnerTube::new(&dir);
        let q = tube.query();
        assert!(q.watches_session);
        let jp = ContentLocale::new(Some("ja".into()), Some("JP".into()));
        let q = q
            .field_mask("contents")
            .locale(jp)
            .no_retries()
            .without_visitor();
        let unwatched = q.no_session_watch();
        assert!(!unwatched.watches_session);
        assert_eq!(unwatched.field_mask, Some("contents"));
        assert_eq!(unwatched.resolved_locale().gl(), Some("JP"));
        assert_eq!(unwatched.retries, 0);
        assert!(!unwatched.needs_visitor && !unwatched.signed_in);
    }

    #[tokio::test]
    async fn a_pinned_query_keeps_its_account_through_a_switch() {
        let dir = std::env::temp_dir().join(format!("lily-pin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tube = InnerTube::new(&dir);
        let login = |raw: &str| serde_json::from_str::<Login>(raw).unwrap();
        let first = tube
            .0
            .store
            .add(login(r#"{"cookie":"SID=a; SAPISID=one","page":"111"}"#));
        let pin = tube.pin(None);
        let signed = |pin: &Pin| {
            let q = tube.query().signing_in_as(Some(pin.clone())).signed_in();
            q.login()
                .map(|(login, stored)| (login.cookie.clone(), login.page.clone(), stored))
        };

        // renewed cookies of the same account and channel are picked up
        assert!(
            tube.0
                .store
                .take_cookies("SID=a; SAPISID=one", ["SID=b; Domain=.youtube.com"])
        );
        assert_eq!(
            signed(&pin),
            Some(("SID=b; SAPISID=one".into(), Some("111".into()), true))
        );
        let pin = tube.pin(Some(&pin));

        // switching channel on the same login keeps the pinned brand channel
        assert!(tube.choose_page(first, None).await);
        assert_eq!(
            signed(&pin),
            Some(("SID=b; SAPISID=one".into(), Some("111".into()), false))
        );
        let mut edit_body = json!({ "playlistId": "PL1" });
        let pinned_query = tube.query().signing_in_as(Some(pin.clone())).signed_in();
        let pinned_login = pinned_query.login().map(|(l, _)| l);
        let ctx = pinned_query.client_context(REMIX, None);
        build_request_body(
            &mut edit_body,
            &ctx,
            "browse/edit_playlist",
            pinned_login.as_deref(),
        );
        assert_eq!(edit_body["context"]["user"]["onBehalfOfUser"], "111");

        // switching to another login or signing out still keeps the pinned login and page
        let second = tube
            .0
            .store
            .add(login(r#"{"cookie":"SAPISID=two","page":"222"}"#));
        assert_eq!(
            signed(&pin),
            Some(("SID=b; SAPISID=one".into(), Some("111".into()), false))
        );
        assert!(tube.activate(first).await);
        let (snap_id, snap_page, _, snap_pin) = tube.active_snapshot().unwrap();
        assert_eq!((snap_id, snap_page), (first, None));
        assert_eq!(snap_pin.login().unwrap().cookie, "SID=b; SAPISID=one");
        assert_eq!(
            tube.sign_out_id(second).await,
            None,
            "non-active sign-out ignored"
        );
        let rev_first = tube.sign_out_id(first).await.expect("signed out first");
        assert_eq!(rev_first, tube.store_revision());
        assert_eq!(tube.active_id(), Some(second));
        let rev_second = tube.sign_out_id(second).await.expect("signed out second");
        assert_eq!(rev_second, tube.store_revision());
        assert!(rev_second > rev_first);
        assert!(tube.active_snapshot().is_none());
        assert_eq!(
            signed(&tube.pin(Some(&pin))),
            Some(("SID=b; SAPISID=one".into(), Some("111".into()), false))
        );
        assert_eq!(signed(&Pin(None)), None, "pinned signed out");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn on_behalf_of_user_respects_endpoints_and_channel_switches() {
        let dir = std::env::temp_dir().join(format!("lily-obou-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tube = InnerTube::new(&dir);
        let login = |raw: &str| serde_json::from_str::<Login>(raw).unwrap();
        let first = tube
            .0
            .store
            .add(login(r#"{"cookie":"SAPISID=one","page":"98765"}"#));
        let query = tube.query().signed_in();
        let ctx = query.client_context(REMIX, None);
        let active = query.login().map(|(l, _)| l);

        for endpoint in ["browse", "account/account_menu", "guide"] {
            let mut body = json!({});
            build_request_body(&mut body, &ctx, endpoint, active.as_deref());
            assert_eq!(
                body["context"]["user"]["onBehalfOfUser"], "98765",
                "{endpoint} sends onBehalfOfUser"
            );
        }
        for endpoint in ["player", "account/accounts_list"] {
            let mut body = json!({});
            build_request_body(&mut body, &ctx, endpoint, active.as_deref());
            assert!(
                body["context"].get("user").is_none(),
                "{endpoint} omits onBehalfOfUser"
            );
        }

        // rebuilding after switching back to own channel drops context.user completely
        assert!(tube.choose_page(first, None).await);
        let own = tube.query().signed_in().login().map(|(l, _)| l);
        let mut body = json!({ "browseId": "FEmusic_home" });
        build_request_body(&mut body, &ctx, "browse", active.as_deref());
        assert_eq!(body["context"]["user"]["onBehalfOfUser"], "98765");
        build_request_body(&mut body, &ctx, "browse", own.as_deref());
        assert!(body["context"].get("user").is_none());

        // signed-out queries never include onBehalfOfUser
        let mut anon = json!({});
        build_request_body(&mut anon, &ctx, "browse", None);
        assert!(anon["context"].get("user").is_none());

        // removing an inactive account keeps visitor, while signing out active clears it
        let second = tube.0.store.add(login(r#"{"cookie":"SAPISID=two"}"#));
        let (_, gen0) = tube.cached_visitor();
        assert!(tube.adopt_visitor("visitor_active", gen0));
        assert!(
            !tube.remove_inactive(second).await,
            "refuses to remove active"
        );
        assert!(tube.remove_inactive(first).await);
        assert_eq!(
            tube.cached_visitor().0.as_deref(),
            Some("visitor_active"),
            "inactive removal keeps visitor"
        );
        assert!(tube.sign_out_id(second).await.is_some());
        assert_eq!(
            tube.cached_visitor().0,
            None,
            "active removal clears visitor"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn effective_field_mask_and_retry_delay_handle_cold_visitor_and_retry_after() {
        assert_eq!(
            effective_field_mask("contents", false),
            Cow::Borrowed("contents")
        );
        assert_eq!(
            effective_field_mask("contents", true),
            Cow::Owned::<str>("responseContext.visitorData,contents".into())
        );
        assert_eq!(
            effective_field_mask("responseContext.serviceTrackingParams,contents", true),
            Cow::Owned::<str>("responseContext(visitorData,serviceTrackingParams),contents".into())
        );
        assert_eq!(
            effective_field_mask("responseContext.visitorData,contents", true),
            Cow::Borrowed("responseContext.visitorData,contents")
        );

        assert_eq!(
            retry_delay(true, 0, 2, Some(Duration::from_secs(3))),
            Some(Duration::from_secs(3))
        );
        assert_eq!(
            retry_delay(true, 0, 2, Some(Duration::from_secs(5))),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            retry_delay(true, 0, 2, Some(Duration::from_secs(6))),
            None,
            "Retry-After past 5s fails fast"
        );
        assert_eq!(retry_delay(true, 1, 2, None), Some(Duration::from_secs(3)));
        assert_eq!(retry_delay(false, 0, 2, None), None);
        assert_eq!(retry_delay(true, 2, 2, None), None);
    }
}
