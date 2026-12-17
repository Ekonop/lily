//! YouTube's web player, cut down to its unscrambling code and run in
//! QuickJS.

use std::{
    fmt,
    fs::File,
    hash::{DefaultHasher, Hash, Hasher},
    io::BufReader,
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use rquickjs::{Context, Ctx, Function, Object, Runtime, Value};
use serde::{Deserialize, Serialize};
use tokio::sync::{oneshot, watch};

use super::{WEB_USER_AGENT, diag, trim};
use crate::{
    http::{ConditionalReply, FetchError},
    lru::LruCache,
};

const IFRAME_API: &str = "https://www.youtube.com/iframe_api";
const IFRAME_API_LIMIT: usize = 512 * 1024;
/// Caps player script downloads at 16 MiB so hostile answers cannot exhaust RAM.
const PLAYER_SCRIPT_LIMIT: usize = 16 << 20;
/// Well under the 2 MB solver thread and 8 MB runtime threads it runs on, so
/// deep recursion throws in QuickJS instead of aborting the app.
const QUICKJS_STACK: usize = 1024 * 1024;
/// A solve takes under 2 MB, so a broken player fails instead of bloating.
const QUICKJS_MEMORY: usize = 32 * 1024 * 1024;
const QUICKJS_TIME: Duration = Duration::from_secs(2);
// Drops the warmed QuickJS runtime after 30 seconds of quiet.
const QUICKJS_IDLE: Duration = Duration::from_secs(30);
const QUICKJS_GC_THRESHOLD: usize = 256 * 1024;
const LOAD_BACKOFF: Duration = Duration::from_secs(10 * 60);
/// How often the held player is checked against YouTube's current one.
const PLAYER_RECHECK: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_CLOCK_SKEW_SECS: u64 = 60 * 60;
const UNREADABLE_CAP: usize = 16;
const N_CACHE_CAP: usize = 64;
const CHECK_N: &str = "abcdefghijklmnop";
const CHECK_SIG: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcdefghijklmnopqrstuvwxyz";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn hash_str(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

mod arc_str {
    use std::sync::Arc;

    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &Arc<str>, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(value)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Arc<str>, D::Error> {
        String::deserialize(deserializer).map(Arc::from)
    }
}

/// The cut-down player for one YouTube player version.
#[derive(Serialize, Deserialize, Clone)]
pub struct Player {
    pub id: String,
    /// Signature timestamp, which player requests must quote.
    pub sts: u32,
    #[serde(with = "arc_str")]
    pub(super) code: Arc<str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iframe_etag: Option<String>,
    #[serde(skip)]
    pub(super) code_hash: OnceLock<u64>,
}

fn cache_path() -> PathBuf {
    crate::settings::data_dir().join("player.json")
}

fn unreadable_path() -> PathBuf {
    crate::settings::data_dir().join("player-unreadable.json")
}

/// Time left on a disk-cached player's 24 h TTL, guarding against future clock skew.
fn remaining_ttl(checked_at: Option<u64>, now_unix: u64) -> Duration {
    let Some(at) = checked_at else {
        return Duration::ZERO;
    };
    if at > now_unix.saturating_add(MAX_CLOCK_SKEW_SECS) {
        return Duration::ZERO;
    }
    let age = Duration::from_secs(now_unix.saturating_sub(at));
    PLAYER_RECHECK.saturating_sub(age)
}

/// Updates `checked_at` and `iframe_etag` after a 304 or same-version 200 check.
fn apply_etag_update(
    kept: &mut Player,
    reply_etag: Option<String>,
    not_modified: bool,
    now_unix: u64,
) {
    kept.checked_at = Some(now_unix);
    let valid = reply_etag.filter(|e| crate::settings::etag_is_valid(e));
    if not_modified {
        if valid.is_some() {
            kept.iframe_etag = valid;
        }
    } else {
        kept.iframe_etag = valid;
    }
}

fn save_player(player: &Player) {
    if let Ok(json) = serde_json::to_vec(player) {
        tokio::task::spawn_blocking(move || crate::settings::write_atomic(&cache_path(), &json));
    }
}

fn player_id(iframe_api: &str) -> Option<String> {
    for marker in [r"player\/", "player/"] {
        if let Some(start) = iframe_api.find(marker) {
            let id: String = iframe_api[start + marker.len()..].chars().take(8).collect();
            if id.len() == 8 && id.chars().all(|c| c.is_ascii_hexdigit()) {
                return Some(id);
            }
        }
    }
    None
}

fn signature_timestamp(player: &str) -> Option<u32> {
    ["signatureTimestamp:", "sts:"].iter().find_map(|marker| {
        let start = player.find(marker)? + marker.len();
        let digits: String = player[start..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        digits.parse().ok()
    })
}

async fn text(url: &str) -> Result<String, FetchError> {
    let response = crate::http::client()
        .get(url)
        .header(reqwest::header::USER_AGENT, WEB_USER_AGENT)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| {
            let e = e.without_url();
            FetchError {
                message: format!("could not fetch the player: {e}"),
                ..FetchError::from(e)
            }
        })?;
    crate::http::read_text(response, PLAYER_SCRIPT_LIMIT)
        .await
        .map_err(|e| FetchError {
            message: format!("could not fetch the player: {e}"),
            ..e
        })
}

enum IframeVersion {
    NotModified { etag: Option<String> },
    Modified { id: String, etag: Option<String> },
}

async fn fetch_iframe_version(etag: Option<&str>) -> Result<IframeVersion, FetchError> {
    let request = crate::http::client()
        .get(IFRAME_API)
        .header(reqwest::header::USER_AGENT, WEB_USER_AGENT);
    match crate::http::conditional_get(request, etag, IFRAME_API_LIMIT).await? {
        ConditionalReply::NotModified { etag } => Ok(IframeVersion::NotModified { etag }),
        ConditionalReply::Modified { bytes, etag } => {
            let iframe = String::from_utf8_lossy(&bytes);
            let id = player_id(&iframe)
                .ok_or_else(|| FetchError::from("could not find the player version"))?;
            Ok(IframeVersion::Modified { id, etag })
        }
    }
}

async fn current_version_fetch() -> Result<(String, Option<String>), FetchError> {
    match fetch_iframe_version(None).await? {
        IframeVersion::Modified { id, etag } => Ok((id, etag)),
        IframeVersion::NotModified { .. } => {
            Err(FetchError::from("unexpected 304 without an ETag"))
        }
    }
}

/// YouTube's current player version.
pub async fn current_version() -> Result<String, String> {
    current_version_fetch()
        .await
        .map(|(id, _)| id)
        .map_err(|e| e.to_string())
}

/// Why loading a player version failed.
pub enum LoadError {
    /// Could not fetch `base.js`; transient, so the same version may work later.
    Fetch(String),
    /// `base.js` arrived but could not be read, trimmed or verified.
    Unreadable(String),
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fetch(e) | Self::Unreadable(e) => f.write_str(e),
        }
    }
}

enum LoadFetchError {
    Fetch(FetchError),
    Unreadable(String),
}

impl LoadFetchError {
    #[cfg(test)]
    fn into_fetch_error(self) -> FetchError {
        match self {
            Self::Fetch(e) => e,
            Self::Unreadable(e) => FetchError::from(e),
        }
    }

    fn into_load_error(self) -> LoadError {
        match self {
            Self::Fetch(e) => LoadError::Fetch(e.to_string()),
            Self::Unreadable(e) => LoadError::Unreadable(e),
        }
    }
}

#[cfg(test)]
async fn load_current_fetch() -> Result<Player, FetchError> {
    let (id, etag) = current_version_fetch().await?;
    load_player_fetch(id, etag)
        .await
        .map_err(LoadFetchError::into_fetch_error)
}

/// The cut-down current player.
#[cfg(test)]
pub async fn load_current() -> Result<Player, String> {
    load_current_fetch().await.map_err(|e| e.to_string())
}

/// Persistent list of broken player IDs (oldest first, capped at 16) so
/// restarts never re-download a version we already failed to trim or verify.
struct UnreadableIds {
    path: PathBuf,
    loaded: bool,
    ids: Vec<String>,
}

impl UnreadableIds {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            loaded: false,
            ids: Vec::new(),
        }
    }

    fn ensure_loaded(&mut self) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        if let Some(saved) = crate::settings::read_json_within::<Vec<String>>(&self.path, 64 * 1024)
        {
            let mut deduped = Vec::new();
            for id in saved {
                if id.is_empty() {
                    continue;
                }
                deduped.retain(|existing| existing != &id);
                deduped.push(id);
            }
            if deduped.len() > UNREADABLE_CAP {
                let excess = deduped.len() - UNREADABLE_CAP;
                deduped.drain(..excess);
            }
            self.ids = deduped;
        }
    }

    fn contains(&mut self, id: &str) -> bool {
        self.ensure_loaded();
        self.ids.iter().any(|existing| existing == id)
    }

    fn record(&mut self, id: String) {
        self.ensure_loaded();
        self.ids.retain(|existing| existing != &id);
        self.ids.push(id);
        if self.ids.len() > UNREADABLE_CAP {
            let excess = self.ids.len() - UNREADABLE_CAP;
            self.ids.drain(..excess);
        }
        let _ = crate::settings::save_json(&self.path, &self.ids, "unreadable player versions");
    }
}

struct CheckTiming {
    next_check: Instant,
    last_check: Option<Instant>,
}

type PlayerWaiter = watch::Receiver<Option<Result<Arc<Player>, FetchError>>>;

// Frees the in-flight slot when its load ends, even by a panic, unless a newer load took it.
struct ClearInflight {
    slot: &'static Mutex<Option<PlayerWaiter>>,
    rx: PlayerWaiter,
}

impl Drop for ClearInflight {
    fn drop(&mut self) {
        let mut slot = lock(self.slot);
        if slot.as_ref().is_some_and(|rx| rx.same_channel(&self.rx)) {
            *slot = None;
        }
    }
}

/// One shared player cache for both signed-in Premium and signed-out token paths,
/// rechecked every 24 h or sooner after a stream refusal.
struct PlayerCache {
    player: tokio::sync::Mutex<Option<Arc<Player>>>,
    /// Cancel-safe fan-out for cold loads and awaited refreshes.
    inflight: Mutex<Option<PlayerWaiter>>,
    timing: Mutex<CheckTiming>,
    suspect: AtomicBool,
    from_disk: AtomicBool,
    load_failed: Mutex<Option<Instant>>,
    unreadable: Mutex<UnreadableIds>,
}

static PLAYER_CACHE: OnceLock<PlayerCache> = OnceLock::new();

impl PlayerCache {
    fn new() -> Self {
        Self::with_unreadable_path(unreadable_path())
    }

    fn with_unreadable_path(path: PathBuf) -> Self {
        let now = Instant::now();
        Self {
            player: tokio::sync::Mutex::new(None),
            inflight: Mutex::new(None),
            timing: Mutex::new(CheckTiming {
                next_check: now + PLAYER_RECHECK,
                last_check: Some(now),
            }),
            suspect: AtomicBool::new(false),
            from_disk: AtomicBool::new(false),
            load_failed: Mutex::new(None),
            unreadable: Mutex::new(UnreadableIds::new(path)),
        }
    }

    fn shared() -> &'static Self {
        PLAYER_CACHE.get_or_init(Self::new)
    }

    fn evict(&self) {
        if let Ok(mut slot) = self.player.try_lock() {
            *slot = None;
        }
    }

    fn suspect(&self) {
        self.suspect.store(true, Ordering::Relaxed);
    }

    /// Sets recheck timing from a disk-loaded player; returns whether a check is already due.
    fn load_from_disk_timing(&self, checked_at: Option<u64>, now: Instant, now_unix: u64) -> bool {
        let remaining = remaining_ttl(checked_at, now_unix);
        let mut timing = lock(&self.timing);
        timing.next_check = now + remaining;
        timing.last_check = None;
        self.from_disk.store(true, Ordering::Relaxed);
        remaining.is_zero()
    }

    /// Due every 24 h, immediately on a suspect disk copy, or after `LOAD_BACKOFF` when suspect.
    fn take_check(&self, now: Instant) -> bool {
        let mut timing = lock(&self.timing);
        let suspect = self.suspect.load(Ordering::Relaxed);
        let from_disk = self.from_disk.load(Ordering::Relaxed);
        let backoff_elapsed = timing
            .last_check
            .is_none_or(|last| now.saturating_duration_since(last) >= LOAD_BACKOFF);
        let due = now >= timing.next_check || (suspect && (from_disk || backoff_elapsed));
        if !due {
            return false;
        }
        timing.next_check = now + PLAYER_RECHECK;
        timing.last_check = Some(now);
        self.suspect.store(false, Ordering::Relaxed);
        self.from_disk.store(false, Ordering::Relaxed);
        true
    }

    /// Skips the held version and any version already known to be unreadable.
    fn should_load(&self, held: &str, id: &str) -> bool {
        id != held && !lock(&self.unreadable).contains(id)
    }

    fn is_unreadable(&self, id: &str) -> bool {
        lock(&self.unreadable).contains(id)
    }

    fn record_failed(&self, id: String) {
        lock(&self.unreadable).record(id);
    }

    async fn fetch_current(&self) -> Result<Player, FetchError> {
        let (id, etag) = current_version_fetch().await?;
        if self.is_unreadable(&id) {
            return Err(FetchError::from("the current player version is unreadable"));
        }
        match load_player_fetch(id.clone(), etag).await {
            Ok(player) => Ok(player),
            Err(LoadFetchError::Unreadable(msg)) => {
                self.record_failed(id);
                Err(FetchError::from(msg))
            }
            Err(LoadFetchError::Fetch(err)) => Err(err),
        }
    }

    async fn await_waiter(mut rx: PlayerWaiter) -> Result<Arc<Player>, FetchError> {
        loop {
            if let Some(result) = rx.borrow().clone() {
                return result;
            }
            if rx.changed().await.is_err() {
                return Err(FetchError::from("player load cancelled"));
            }
        }
    }

    /// Runs `work` on a detached task so cancelling one caller never cancels waiting callers.
    async fn fan_out<F, Fut>(&'static self, work: F) -> Result<Arc<Player>, FetchError>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<Arc<Player>, FetchError>> + Send,
    {
        let rx = {
            let mut slot = lock(&self.inflight);
            if let Some(existing) = slot.as_ref() {
                existing.clone()
            } else {
                let (tx, rx) = watch::channel(None);
                *slot = Some(rx.clone());
                let own = rx.clone();
                // Built inside the task, as a runtime shutting down drops it while we hold the lock.
                tokio::spawn(async move {
                    let _clear = ClearInflight {
                        slot: &self.inflight,
                        rx: own,
                    };
                    let result = work().await;
                    let _ = tx.send(Some(result));
                });
                rx
            }
        };
        Self::await_waiter(rx).await
    }

    async fn get(&'static self, await_fresh: bool) -> Result<Arc<Player>, FetchError> {
        {
            let slot = self.player.lock().await;
            if let Some(player) = slot.as_ref() {
                let held = Arc::clone(player);
                drop(slot);
                if self.take_check(Instant::now()) {
                    if await_fresh {
                        let res = self
                            .fan_out(move || async move {
                                let _ = self.recheck(&held).await;
                                let current = self.player.lock().await;
                                Ok(current.clone().unwrap_or(held))
                            })
                            .await;
                        return res;
                    }
                    self.check_behind(&held, false);
                } else if await_fresh {
                    let waiter = lock(&self.inflight).clone();
                    if let Some(rx) = waiter {
                        return Self::await_waiter(rx).await;
                    }
                }
                return Ok(held);
            }
        }
        if lock(&self.load_failed).is_some_and(|at| at.elapsed() < LOAD_BACKOFF) {
            return Err(FetchError::from(
                "waiting before preparing the player again",
            ));
        }
        self.fan_out(move || async move {
            {
                let slot = self.player.lock().await;
                if let Some(player) = slot.as_ref() {
                    return Ok(Arc::clone(player));
                }
            }
            // At launch a fresh saved player plays right away with zero network checks.
            if let Some(saved) = saved_player().await {
                let now = Instant::now();
                let due = self.load_from_disk_timing(saved.checked_at, now, super::unix_secs());
                let saved = Arc::new(saved);
                *self.player.lock().await = Some(Arc::clone(&saved));
                if due && self.take_check(now) {
                    if await_fresh {
                        if let Err(e) = self.recheck(&saved).await {
                            self.suspect();
                            diag(format!("could not check the player: {e}"));
                        }
                        let current = self.player.lock().await;
                        return Ok(current.clone().unwrap_or(saved));
                    }
                    self.check_behind(&saved, true);
                }
                return Ok(saved);
            }
            match self.fetch_current().await {
                Ok(player) => {
                    let player = Arc::new(player);
                    let now = Instant::now();
                    *self.player.lock().await = Some(Arc::clone(&player));
                    {
                        let mut timing = lock(&self.timing);
                        timing.next_check = now + PLAYER_RECHECK;
                        timing.last_check = Some(now);
                    }
                    self.suspect.store(false, Ordering::Relaxed);
                    self.from_disk.store(false, Ordering::Relaxed);
                    *lock(&self.load_failed) = None;
                    Ok(player)
                }
                Err(e) => {
                    if !e.offline {
                        *lock(&self.load_failed) = Some(Instant::now());
                    }
                    Err(e)
                }
            }
        })
        .await
    }

    // Updates the cached player only if the slot wasn't evicted while rechecking.
    async fn replace_if_loaded(&self, player: Player, require_same_id: bool) {
        let mut slot = self.player.lock().await;
        let should_replace = if require_same_id {
            slot.as_ref().is_some_and(|p| p.id == player.id)
        } else {
            slot.is_some()
        };
        if should_replace {
            *slot = Some(Arc::new(player));
        }
    }

    fn check_behind(&'static self, held: &Arc<Player>, saved: bool) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let held = Arc::clone(held);
        rt.spawn(async move {
            if let Err(e) = self.recheck(&held).await {
                if saved {
                    self.suspect();
                }
                diag(format!("could not check the player: {e}"));
            }
        });
    }

    async fn recheck(&self, held: &Player) -> Result<(), String> {
        let (id, etag) = match fetch_iframe_version(held.iframe_etag.as_deref())
            .await
            .map_err(|e| e.to_string())?
        {
            IframeVersion::NotModified { etag } => {
                let mut updated = held.clone();
                apply_etag_update(&mut updated, etag, true, super::unix_secs());
                save_player(&updated);
                self.replace_if_loaded(updated, true).await;
                return Ok(());
            }
            IframeVersion::Modified { id, etag } => (id, etag),
        };
        if id == held.id {
            let mut updated = held.clone();
            apply_etag_update(&mut updated, etag, false, super::unix_secs());
            save_player(&updated);
            self.replace_if_loaded(updated, true).await;
            log::debug!("the Premium player {id} is still current");
            return Ok(());
        }
        if !self.should_load(&held.id, &id) {
            log::debug!("the Premium player {id} is known unreadable");
            return Ok(());
        }
        match load_player_fetch(id.clone(), etag).await {
            Ok(player) => {
                diag(format!("player {} replaces {}", player.id, held.id));
                self.replace_if_loaded(player, false).await;
                Ok(())
            }
            Err(LoadFetchError::Unreadable(msg)) => {
                self.record_failed(id);
                Err(msg)
            }
            Err(LoadFetchError::Fetch(err)) => Err(err.to_string()),
        }
    }
}

/// The cached trimmed player, loaded from `player.json` or fetched on demand;
/// with `await_fresh`, waits for any due refresh.
pub(crate) async fn cached_player(await_fresh: bool) -> Result<Arc<Player>, FetchError> {
    PlayerCache::shared().get(await_fresh).await
}

// Clears the cached trimmed player so it reloads lazily from disk next time.
pub fn evict_player() {
    if let Some(cache) = PLAYER_CACHE.get() {
        cache.evict();
    }
}

/// Marks the cached player suspect so it gets rechecked sooner.
pub(crate) fn suspect_player() {
    PlayerCache::shared().suspect();
}

/// The player last cut down and checked, whatever its version. Read off
/// Tokio's workers, as a sleeping disk can take a while.
pub async fn saved_player() -> Option<Player> {
    let read = || -> Option<Player> {
        let file = File::open(cache_path()).ok()?;
        serde_json::from_reader(BufReader::new(file)).ok()
    };
    tokio::task::spawn_blocking(read).await.ok()?
}

/// Fetches, cuts down and checks player version `id`, then saves it.
pub async fn load_player(id: String) -> Result<Player, LoadError> {
    load_player_fetch(id, None)
        .await
        .map_err(LoadFetchError::into_load_error)
}

async fn load_player_fetch(
    id: String,
    iframe_etag: Option<String>,
) -> Result<Player, LoadFetchError> {
    let started = Instant::now();
    let source = text(&format!(
        "https://www.youtube.com/s/player/{id}/player_ias.vflset/en_US/base.js"
    ))
    .await
    .map_err(LoadFetchError::Fetch)?;
    let fetched = started.elapsed();
    let sts = signature_timestamp(&source).ok_or_else(|| {
        LoadFetchError::Unreadable("could not find the signature timestamp".into())
    })?;
    let (code, trimmed) = tokio::task::spawn_blocking(move || {
        let started = Instant::now();
        let result = trim::trim(&source).map(|code| (Arc::<str>::from(code), started.elapsed()));
        drop(source);
        crate::platform::trim_heap();
        result
    })
    .await
    .map_err(|e| LoadFetchError::Unreadable(e.to_string()))?
    .map_err(LoadFetchError::Unreadable)?;

    let player = Player {
        id,
        sts,
        code,
        checked_at: Some(super::unix_secs()),
        iframe_etag: iframe_etag.filter(|e| crate::settings::etag_is_valid(e)),
        code_hash: OnceLock::new(),
    };
    let check = player.clone();
    tokio::task::spawn_blocking(move || check.verify())
        .await
        .map_err(|e| LoadFetchError::Unreadable(e.to_string()))?
        .map_err(LoadFetchError::Unreadable)?;
    diag(format!(
        "player {}: fetched in {} ms, trimmed to {} KB in {} ms",
        player.id,
        fetched.as_millis(),
        player.code.len() / 1024,
        trimmed.as_millis()
    ));
    save_player(&player);
    Ok(player)
}

type SolveReply = Result<(Option<String>, Option<String>), String>;

struct Job {
    code: Arc<str>,
    hash: u64,
    n: Option<String>,
    sig: Option<String>,
    reply: oneshot::Sender<SolveReply>,
}

struct Warmed {
    code: Arc<str>,
    hash: u64,
    runtime: Runtime,
    context: Context,
}

/// Clears the QuickJS interrupt handler even if evaluation fails or unwinds.
struct Disarm<'a>(&'a Runtime);

impl Drop for Disarm<'_> {
    fn drop(&mut self) {
        self.0.set_interrupt_handler(None);
    }
}

enum SolverMsg {
    Solve(Job),
    Evict,
}

/// Owns a lazily-spawned `"quickjs-solver"` thread that reuses one warmed
/// `Runtime` + `Context` and exits after `idle` quiet.
struct Runner {
    idle: Duration,
    limit: Duration,
    tx: Arc<Mutex<Option<mpsc::Sender<SolverMsg>>>>,
    n_cache: Mutex<LruCache<(u64, String), String>>,
    #[cfg(test)]
    running: Arc<(Mutex<bool>, std::sync::Condvar)>,
}

impl Runner {
    fn new(idle: Duration, limit: Duration) -> Self {
        Self {
            idle,
            limit,
            tx: Arc::new(Mutex::new(None)),
            n_cache: Mutex::new(LruCache::new(N_CACHE_CAP)),
            #[cfg(test)]
            running: Arc::new((Mutex::new(false), std::sync::Condvar::new())),
        }
    }

    fn evict(&self) {
        lock(&self.n_cache).clear();
        let slot = lock(&self.tx);
        if let Some(tx) = slot.as_ref() {
            let _ = tx.send(SolverMsg::Evict);
        }
    }

    #[cfg(test)]
    fn wait_for_idle_exit(&self, timeout: Duration) -> bool {
        let guard = lock(&self.running.0);
        let (guard, _) = self
            .running
            .1
            .wait_timeout_while(guard, timeout, |running| *running)
            .unwrap_or_else(PoisonError::into_inner);
        !*guard
    }

    fn enqueue(
        &self,
        code: Arc<str>,
        hash: u64,
        n: Option<&str>,
        sig: Option<&str>,
    ) -> Result<oneshot::Receiver<SolveReply>, String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        let mut job = Job {
            code,
            hash,
            n: n.map(str::to_owned),
            sig: sig.map(str::to_owned),
            reply: reply_tx,
        };
        let mut slot = lock(&self.tx);
        if let Some(tx) = slot.as_ref() {
            match tx.send(SolverMsg::Solve(job)) {
                Ok(()) => return Ok(reply_rx),
                Err(mpsc::SendError(SolverMsg::Solve(returned))) => {
                    job = returned;
                    *slot = None;
                }
                Err(mpsc::SendError(SolverMsg::Evict)) => unreachable!(),
            }
        }
        let (tx, rx) = mpsc::channel::<SolverMsg>();
        let (idle, limit, tx_slot) = (self.idle, self.limit, Arc::clone(&self.tx));
        #[cfg(test)]
        let running = {
            *lock(&self.running.0) = true;
            Arc::clone(&self.running)
        };
        std::thread::Builder::new()
            .name("quickjs-solver".into())
            .spawn(move || {
                solver_loop(
                    rx,
                    tx_slot,
                    idle,
                    limit,
                    #[cfg(test)]
                    running,
                );
            })
            .map_err(|e| {
                #[cfg(test)]
                {
                    *lock(&self.running.0) = false;
                    self.running.1.notify_all();
                }
                format!("solver thread failed to spawn: {e}")
            })?;
        tx.send(SolverMsg::Solve(job))
            .map_err(|_| "solver thread stopped before starting".to_owned())?;
        *slot = Some(tx);
        Ok(reply_rx)
    }

    async fn solve_async(
        &self,
        code: Arc<str>,
        hash: u64,
        n: Option<&str>,
        sig: Option<&str>,
    ) -> SolveReply {
        if n.is_none() && sig.is_none() {
            return Ok((None, None));
        }
        let cached_n = n.and_then(|v| lock(&self.n_cache).get(&(hash, v.to_owned())).cloned());
        if let Some(solved_n) = cached_n {
            if sig.is_none() {
                return Ok((Some(solved_n), None));
            }
            let rx = self.enqueue(code, hash, None, sig)?;
            let (_, solved_sig) = rx
                .await
                .unwrap_or_else(|_| Err("solver thread stopped".into()))?;
            return Ok((Some(solved_n), solved_sig));
        }
        let rx = self.enqueue(code, hash, n, sig)?;
        let res = rx
            .await
            .unwrap_or_else(|_| Err("solver thread stopped".into()))?;
        if let (Some(n_in), Some(n_out)) = (n, res.0.as_ref()) {
            lock(&self.n_cache).set((hash, n_in.to_owned()), n_out.clone());
        }
        Ok(res)
    }

    #[cfg(test)]
    fn solve(&self, code: Arc<str>, n: Option<&str>, sig: Option<&str>) -> SolveReply {
        let hash = hash_str(&code);
        crate::http::block_on(self.solve_async(code, hash, n, sig))
    }
}

fn solver_loop(
    rx: mpsc::Receiver<SolverMsg>,
    tx_slot: Arc<Mutex<Option<mpsc::Sender<SolverMsg>>>>,
    idle: Duration,
    limit: Duration,
    #[cfg(test)] running: Arc<(Mutex<bool>, std::sync::Condvar)>,
) {
    let try_exit = |rx: &mpsc::Receiver<SolverMsg>| -> Option<SolverMsg> {
        // Drain under the sender lock so a racing job is never dropped on exit.
        let mut slot = lock(&tx_slot);
        if let Ok(msg) = rx.try_recv() {
            return Some(msg);
        }
        *slot = None;
        #[cfg(test)]
        {
            *lock(&running.0) = false;
            running.1.notify_all();
        }
        None
    };
    let mut warmed: Option<Warmed> = None;
    let mut pending: Option<SolverMsg> = None;
    loop {
        let msg = match pending.take() {
            Some(msg) => msg,
            None => match rx.recv_timeout(idle) {
                Ok(msg) => msg,
                Err(mpsc::RecvTimeoutError::Timeout) => match try_exit(&rx) {
                    Some(msg) => msg,
                    None => break,
                },
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    #[cfg(test)]
                    {
                        let _slot = lock(&tx_slot);
                        *lock(&running.0) = false;
                        running.1.notify_all();
                    }
                    break;
                }
            },
        };
        match msg {
            SolverMsg::Solve(job) => {
                let answer = solve_warmed(
                    &mut warmed,
                    job.code,
                    job.hash,
                    job.n.as_deref(),
                    job.sig.as_deref(),
                    limit,
                );
                let _ = job.reply.send(answer);
            }
            SolverMsg::Evict => {
                if warmed.take().is_some() {
                    crate::platform::trim_heap();
                }
                match try_exit(&rx) {
                    Some(next) => pending = Some(next),
                    None => break,
                }
            }
        }
    }
    // Hand freed QuickJS heap pages back to Windows once the warmed runtime drops on exit.
    if warmed.take().is_some() {
        crate::platform::trim_heap();
    }
}

fn format_js_error(ctx: &Ctx<'_>, e: rquickjs::Error) -> String {
    let exception = ctx.catch();
    match exception.as_exception().and_then(|x| x.message()) {
        Some(message) => format!("solver failed: {message}"),
        None => format!("solver failed: {e}"),
    }
}

fn solve_warmed(
    warmed: &mut Option<Warmed>,
    code: Arc<str>,
    code_hash: u64,
    n: Option<&str>,
    sig: Option<&str>,
    limit: Duration,
) -> SolveReply {
    let same = warmed
        .as_ref()
        .is_some_and(|w| Arc::ptr_eq(&w.code, &code) || (w.hash == code_hash && *w.code == *code));
    if !same {
        *warmed = None;
    }
    let (state, cold) = match warmed {
        Some(state) => (state, false),
        None => {
            let runtime = Runtime::new().map_err(|e| e.to_string())?;
            runtime.set_max_stack_size(QUICKJS_STACK);
            runtime.set_memory_limit(QUICKJS_MEMORY);
            let context = Context::full(&runtime).map_err(|e| e.to_string())?;
            let state = warmed.insert(Warmed {
                code,
                hash: code_hash,
                runtime,
                context,
            });
            (state, true)
        }
    };
    let answer = {
        let deadline = Instant::now() + limit;
        let mut ticks = 0u32;
        state.runtime.set_interrupt_handler(Some(Box::new(move || {
            ticks = ticks.wrapping_add(1);
            (ticks & 15) == 0 && Instant::now() > deadline
        })));
        let _disarm = Disarm(&state.runtime);
        let init = if cold {
            let res = state.context.with(|ctx| {
                let fail = |e: rquickjs::Error| format_js_error(&ctx, e);
                ctx.globals()
                    .set("__code", state.code.as_ref())
                    .map_err(fail)?;
                ctx.eval::<(), _>(
                    "globalThis.__s = {n: null, sig: null}; Function('_result', __code)(__s); delete globalThis.__code;",
                )
                .map_err(fail)
            });
            if res.is_ok() {
                // Reclaim cyclic compile garbage and undo QuickJS's GC threshold ratchet.
                state.runtime.run_gc();
                state.runtime.set_gc_threshold(QUICKJS_GC_THRESHOLD);
            }
            res
        } else {
            Ok(())
        };
        init.and_then(|()| {
            state.context.with(|ctx| {
                let fail = |e: rquickjs::Error| format_js_error(&ctx, e);
                let solvers: Object = ctx.globals().get("__s").map_err(fail)?;
                let call = |name: &str, input: &str| -> Result<String, String> {
                    let func: Function = solvers.get(name).map_err(fail)?;
                    let value: Value = func.call((input,)).map_err(fail)?;
                    value
                        .into_string()
                        .and_then(|s| s.to_string().ok())
                        .ok_or_else(|| format!("solver failed: {name} gave no string"))
                };
                let solved_n = n.map(|v| call("n", v)).transpose()?;
                let solved_sig = sig.map(|v| call("sig", v)).transpose()?;
                Ok((solved_n, solved_sig))
            })
        })
    };
    if answer.is_err() {
        *warmed = None;
    }
    answer
}

static RUNNER: OnceLock<Runner> = OnceLock::new();

fn runner() -> &'static Runner {
    RUNNER.get_or_init(|| Runner::new(QUICKJS_IDLE, QUICKJS_TIME))
}

/// Drops the warmed QuickJS runtime immediately without spawning a thread if unused.
pub fn evict_solver() {
    if let Some(runner) = RUNNER.get() {
        runner.evict();
    }
}

impl Player {
    // Exposes player cache eviction through the already re-exported `Player` type.
    pub fn evict_cache() {
        evict_player();
    }

    fn hash(&self) -> u64 {
        *self.code_hash.get_or_init(|| hash_str(&self.code))
    }

    // Checks both unscrambling functions on a one-shot runtime so the global solver stays cold.
    pub(crate) fn verify(&self) -> Result<(), String> {
        let mut local = None;
        let (n, sig) = solve_warmed(
            &mut local,
            Arc::clone(&self.code),
            self.hash(),
            Some(CHECK_N),
            Some(CHECK_SIG),
            QUICKJS_TIME,
        )?;
        drop(local);
        if n.as_deref() == Some(CHECK_N) {
            return Err("the player's n function did nothing".into());
        }
        if sig.as_deref() == Some(CHECK_SIG) {
            return Err("the player's signature function did nothing".into());
        }
        Ok(())
    }

    /// Unscrambles `n` and/or `sig` asynchronously on the warmed QuickJS thread.
    pub(super) async fn solve_parts_async(&self, n: Option<&str>, sig: Option<&str>) -> SolveReply {
        runner()
            .solve_async(Arc::clone(&self.code), self.hash(), n, sig)
            .await
    }

    #[cfg(test)]
    pub fn solve(&self, n: &str, sig: Option<&str>) -> Result<(String, Option<String>), String> {
        let (solved_n, solved_sig) = crate::http::block_on(self.solve_parts_async(Some(n), sig))?;
        Ok((solved_n.unwrap_or_default(), solved_sig))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_player_version_and_timestamp() {
        assert_eq!(
            player_id(r#"...trustedScriptURL("https:\/\/www.youtube.com\/s\/player\/67288f35\/www-widgetapi.vflset")"#).as_deref(),
            Some("67288f35")
        );
        assert_eq!(player_id("nothing here"), None);
        assert_eq!(
            signature_timestamp("x={signatureTimestamp:20744,y:1}"),
            Some(20744)
        );
    }

    #[test]
    fn solves_with_a_trimmed_player() {
        let player = Player {
            id: "test".into(),
            sts: 1,
            code: Arc::from(trim::trim(trim::TEST_PLAYER).unwrap()),
            checked_at: Some(1_700_000_000),
            iframe_etag: Some("\"v1\"".into()),
            code_hash: OnceLock::new(),
        };
        let (n, sig) = player.solve("abc", Some("x/y")).unwrap();
        assert_eq!(n, "cba");
        assert_eq!(sig.as_deref(), Some("y/x"));
        assert!(player.verify().is_ok());

        let json = serde_json::to_vec(&player).unwrap();
        let back: Player = serde_json::from_slice(&json).unwrap();
        assert_eq!(back.code.as_ref(), player.code.as_ref());
        assert_eq!(back.checked_at, Some(1_700_000_000));
        assert_eq!(back.iframe_etag.as_deref(), Some("\"v1\""));
    }

    #[test]
    fn reuses_warmed_context_and_discards_on_change_error_or_idle() {
        // Generous idle window so warm-reuse checks never race with parallel CI load.
        let runner = Runner::new(Duration::from_secs(5), Duration::from_millis(500));
        let counter: Arc<str> = Arc::from(
            "var calls = 0; \
            _result.n = function(x) { calls += 1; \
                if (x === 'boom') throw new Error('bad'); \
                if (x === 'num') return 42; \
                if (x === 'hang') { while (true) {} } \
                return x + ':' + calls; }; \
            _result.sig = function(s) { return s + '!'; };",
        );

        // Warm reuse increments JS state; sig-only works too.
        assert_eq!(
            runner
                .solve(Arc::clone(&counter), Some("a"), Some("s"))
                .unwrap(),
            (Some("a:1".into()), Some("s!".into()))
        );
        assert_eq!(
            runner.solve(Arc::clone(&counter), Some("b"), None).unwrap(),
            (Some("b:2".into()), None)
        );
        assert_eq!(
            runner.solve(Arc::clone(&counter), None, Some("z")).unwrap(),
            (None, Some("z!".into()))
        );

        // Explicit eviction drops the warmed context immediately on the same FIFO queue.
        runner.evict();
        assert_eq!(
            runner
                .solve(Arc::clone(&counter), Some("ev"), None)
                .unwrap()
                .0
                .as_deref(),
            Some("ev:1")
        );

        // Exception discards context so the next solve starts fresh at 1.
        assert!(
            runner
                .solve(Arc::clone(&counter), Some("boom"), None)
                .is_err()
        );
        assert_eq!(
            runner
                .solve(Arc::clone(&counter), Some("c"), None)
                .unwrap()
                .0
                .as_deref(),
            Some("c:1")
        );

        // Non-string return discards context.
        assert!(
            runner
                .solve(Arc::clone(&counter), Some("num"), None)
                .is_err()
        );
        assert_eq!(
            runner
                .solve(Arc::clone(&counter), Some("d"), None)
                .unwrap()
                .0
                .as_deref(),
            Some("d:1")
        );

        // Re-armed interrupt handler catches a hang on an already-warm context.
        let started = Instant::now();
        assert!(
            runner
                .solve(Arc::clone(&counter), Some("hang"), None)
                .is_err()
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(
            runner
                .solve(Arc::clone(&counter), Some("e"), None)
                .unwrap()
                .0
                .as_deref(),
            Some("e:1")
        );

        // Script change resets context.
        let other: Arc<str> = Arc::from("_result.n = function(x) { return 'other:' + x; };");
        assert_eq!(
            runner.solve(other, Some("x"), None).unwrap().0.as_deref(),
            Some("other:x")
        );
        assert_eq!(
            runner
                .solve(Arc::clone(&counter), Some("f"), None)
                .unwrap()
                .0
                .as_deref(),
            Some("f:1")
        );

        // Dedicated short-idle runner waited on deterministically via exit condvar.
        let idle_runner = Runner::new(Duration::from_millis(50), Duration::from_secs(2));
        assert_eq!(
            idle_runner
                .solve(Arc::clone(&counter), Some("first"), None)
                .unwrap()
                .0
                .as_deref(),
            Some("first:1")
        );
        assert!(
            idle_runner.wait_for_idle_exit(Duration::from_secs(5)),
            "idle solver exits deterministically"
        );
        assert!(lock(&idle_runner.tx).is_none());
        assert_eq!(
            idle_runner
                .solve(counter, Some("g"), None)
                .unwrap()
                .0
                .as_deref(),
            Some("g:1")
        );
    }

    #[test]
    fn idle_exit_never_drops_a_racing_solve() {
        let runner = Arc::new(Runner::new(
            Duration::from_millis(2),
            Duration::from_secs(2),
        ));
        let script: Arc<str> = Arc::from("_result.n = function(x) { return x + '!'; };");
        for i in 0..40 {
            if i % 3 == 0 {
                std::thread::sleep(Duration::from_millis(2));
            }
            let got = runner
                .solve(Arc::clone(&script), Some("ok"), None)
                .expect("racing solve must not fail with solver thread stopped");
            assert_eq!(got.0.as_deref(), Some("ok!"));
        }
        assert!(
            runner.wait_for_idle_exit(Duration::from_secs(5)),
            "solver shuts down cleanly after racing solves finish"
        );
    }

    #[test]
    fn evict_solver_is_safe_before_first_solve() {
        let fresh = Runner::new(Duration::from_secs(5), Duration::from_secs(2));
        fresh.evict();
        assert!(lock(&fresh.tx).is_none(), "evict never spawns a thread");
        evict_solver();
    }

    #[test]
    fn evict_exits_solver_thread_and_clears_player_cache() {
        let runner = Runner::new(Duration::from_secs(60), Duration::from_secs(2));
        let script: Arc<str> = Arc::from("_result.n = function(x) { return x + '!'; };");
        assert_eq!(
            runner
                .solve(Arc::clone(&script), Some("a"), None)
                .unwrap()
                .0
                .as_deref(),
            Some("a!")
        );
        runner.evict();
        assert!(
            runner.wait_for_idle_exit(Duration::from_secs(5)),
            "evict exits solver thread without waiting for idle"
        );
        assert!(lock(&runner.tx).is_none());
        assert_eq!(
            runner.solve(script, Some("b"), None).unwrap().0.as_deref(),
            Some("b!")
        );
        runner.evict();
        assert!(runner.wait_for_idle_exit(Duration::from_secs(5)));

        let cache = PlayerCache::with_unreadable_path(
            std::env::temp_dir().join(format!("lily-evict-test-{}.json", std::process::id())),
        );
        *cache.player.try_lock().unwrap() = Some(Arc::new(Player {
            id: "test".into(),
            sts: 1,
            code: Arc::from(""),
            checked_at: None,
            iframe_etag: None,
            code_hash: OnceLock::new(),
        }));
        cache.evict();
        assert!(cache.player.try_lock().unwrap().is_none());

        // Background rechecks must never repopulate an evicted slot.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let make = |id: &str, checked_at| Player {
            id: id.into(),
            sts: 1,
            code: Arc::from(""),
            checked_at: Some(checked_at),
            iframe_etag: None,
            code_hash: OnceLock::new(),
        };
        rt.block_on(async {
            cache.replace_if_loaded(make("test", 10), true).await;
            assert!(cache.player.lock().await.is_none());
            cache.replace_if_loaded(make("newer", 20), false).await;
            assert!(cache.player.lock().await.is_none());

            *cache.player.lock().await = Some(Arc::new(make("test", 1)));
            cache.replace_if_loaded(make("other", 2), true).await;
            assert_eq!(cache.player.lock().await.as_ref().unwrap().id, "test");
            cache.replace_if_loaded(make("test", 3), true).await;
            assert_eq!(
                cache.player.lock().await.as_ref().unwrap().checked_at,
                Some(3)
            );
            cache.replace_if_loaded(make("newer", 4), false).await;
            assert_eq!(cache.player.lock().await.as_ref().unwrap().id, "newer");
        });
    }

    #[test]
    fn stops_a_player_that_never_finishes() {
        let runner = Runner::new(Duration::from_secs(5), Duration::from_millis(250));
        let started = Instant::now();
        assert!(
            runner
                .solve(Arc::from("while (true) {}"), Some("abc"), None)
                .is_err()
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "stopped at the time limit"
        );
        assert!(
            runner
                .solve(
                    Arc::from("var a = []; while (true) a.push(new Array(1e5).fill(1));"),
                    Some("abc"),
                    None
                )
                .is_err(),
            "stopped at the memory limit"
        );
    }

    #[test]
    fn decodes_legacy_player_json_without_checked_at_or_etag() {
        let legacy = r#"{"id":"67288f35","sts":20744,"code":"_result.n = x => x;"}"#;
        let player: Player = serde_json::from_str(legacy).unwrap();
        assert_eq!(player.id, "67288f35");
        assert_eq!(player.sts, 20744);
        assert_eq!(player.checked_at, None);
        assert_eq!(player.iframe_etag, None);
    }

    #[test]
    fn skips_launch_recheck_within_24h_and_refreshes_immediately_on_disk_suspect() {
        let path =
            std::env::temp_dir().join(format!("lily-unreadable-ttl-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let cache = PlayerCache::with_unreadable_path(path.clone());
        let now = Instant::now();
        let unix = 1_700_000_000u64;

        // Fresh disk player (checked 2 h ago) skips launch recheck.
        assert!(!cache.load_from_disk_timing(Some(unix - 2 * 3600), now, unix));
        assert!(!cache.take_check(now));
        assert!(!cache.take_check(now + Duration::from_secs(21 * 3600)));

        // A suspect failure on a disk-loaded player triggers immediately without waiting 10 min.
        cache.suspect();
        assert!(cache.take_check(now + Duration::from_secs(5)));
        assert!(!cache.take_check(now + Duration::from_secs(5)));

        // Subsequent suspect waits out `LOAD_BACKOFF`, then fires; otherwise waits 24 h.
        let checked = now + Duration::from_secs(5);
        cache.suspect();
        assert!(!cache.take_check(checked));
        assert!(cache.take_check(checked + LOAD_BACKOFF));
        let next = checked + LOAD_BACKOFF;
        assert!(!cache.take_check(next + LOAD_BACKOFF));
        assert!(cache.take_check(next + PLAYER_RECHECK));

        // Legacy missing `checked_at` or far-future clock skew marks check due immediately.
        assert!(cache.load_from_disk_timing(None, now, unix));
        assert!(cache.load_from_disk_timing(Some(unix + MAX_CLOCK_SKEW_SECS + 10), now, unix));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn persists_unreadable_player_ids_capped_at_16_across_restarts() {
        let path =
            std::env::temp_dir().join(format!("lily-unreadable-cap-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);

        let cache = PlayerCache::with_unreadable_path(path.clone());
        assert!(!cache.should_load("aaaa", "aaaa"));
        assert!(cache.should_load("aaaa", "bbbb"));
        for i in 0..(UNREADABLE_CAP + 3) {
            cache.record_failed(format!("bad{i:02}"));
        }
        // Re-recording an existing ID moves it to newest without duplicating.
        cache.record_failed("bad03".into());

        // Reload in a fresh `PlayerCache` to simulate app restart.
        let reloaded = PlayerCache::with_unreadable_path(path.clone());
        assert!(reloaded.should_load("held", "bad00"), "oldest evicted");
        assert!(reloaded.should_load("held", "bad01"), "oldest evicted");
        assert!(reloaded.should_load("held", "bad02"), "oldest evicted");
        for i in 3..(UNREADABLE_CAP + 3) {
            assert!(
                !reloaded.should_load("held", &format!("bad{i:02}")),
                "retained across restarts"
            );
        }
        let saved: Vec<String> = crate::settings::read_json(&path).unwrap();
        assert_eq!(saved.len(), UNREADABLE_CAP);
        assert_eq!(saved.last().map(String::as_str), Some("bad03"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn validates_updates_and_clears_iframe_etag_across_200_and_304() {
        let mut player = Player {
            id: "67288f35".into(),
            sts: 20744,
            code: Arc::from(""),
            checked_at: None,
            iframe_etag: Some("\"old\"".into()),
            code_hash: OnceLock::new(),
        };

        // 304 without ETag keeps existing ETag and bumps checked_at.
        apply_etag_update(&mut player, None, true, 100);
        assert_eq!(player.checked_at, Some(100));
        assert_eq!(player.iframe_etag.as_deref(), Some("\"old\""));

        // 304 with invalid ETag ignores the invalid header and keeps existing ETag.
        apply_etag_update(&mut player, Some("bad\r\nheader".into()), true, 150);
        assert_eq!(player.iframe_etag.as_deref(), Some("\"old\""));

        // 304 with new valid ETag replaces it.
        apply_etag_update(&mut player, Some("W/\"new\"".into()), true, 200);
        assert_eq!(player.iframe_etag.as_deref(), Some("W/\"new\""));

        // 200 omitting ETag clears stale ETag.
        apply_etag_update(&mut player, None, false, 300);
        assert_eq!(player.checked_at, Some(300));
        assert_eq!(player.iframe_etag, None);

        // 200 with valid ETag stores it.
        apply_etag_update(&mut player, Some("\"fresh\"".into()), false, 400);
        assert_eq!(player.iframe_etag.as_deref(), Some("\"fresh\""));
    }

    #[tokio::test]
    async fn player_cache_fan_out_is_cancel_safe_and_script_cap_is_16_mib() {
        use std::sync::atomic::AtomicUsize;
        use tokio::sync::Notify;

        assert_eq!(PLAYER_SCRIPT_LIMIT, 16 * 1024 * 1024);

        let cache: &'static PlayerCache = Box::leak(Box::new(PlayerCache::with_unreadable_path(
            std::env::temp_dir().join(format!("lily-fanout-{}.json", std::process::id())),
        )));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let runs = Arc::new(AtomicUsize::new(0));
        let expected = Arc::new(Player {
            id: "fanout1".into(),
            sts: 123,
            code: Arc::from(""),
            checked_at: None,
            iframe_etag: None,
            code_hash: OnceLock::new(),
        });

        let (s1, r1, c1, e1) = (
            Arc::clone(&started),
            Arc::clone(&release),
            Arc::clone(&runs),
            Arc::clone(&expected),
        );
        let first = tokio::spawn(async move {
            cache
                .fan_out(move || async move {
                    c1.fetch_add(1, Ordering::Relaxed);
                    s1.notify_one();
                    r1.notified().await;
                    Ok(e1)
                })
                .await
        });
        started.notified().await;

        let c2 = Arc::clone(&runs);
        let second = tokio::spawn(async move {
            cache
                .fan_out(move || async move {
                    c2.fetch_add(1, Ordering::Relaxed);
                    panic!("second caller should wait on in-flight task");
                })
                .await
        });
        tokio::task::yield_now().await;

        first.abort();
        assert!(first.await.err().is_some_and(|e| e.is_cancelled()));
        release.notify_waiters();
        let Ok(got) = second.await.unwrap() else {
            panic!("second caller should receive shared player");
        };
        assert_eq!(got.id, "fanout1");
        assert_eq!(runs.load(Ordering::Relaxed), 1);
    }
}
