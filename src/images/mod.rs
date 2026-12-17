//! Loads artwork off the UI thread and caches decoded images on it.

use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    collections::HashMap,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use slint::{Color, Image};
use tokio::{
    runtime::Handle,
    sync::{OwnedSemaphorePermit, Semaphore, oneshot, watch},
    task::AbortHandle,
};

use crate::api::is_fife_rewritable;

mod colour;
mod disk;

use colour::{Decoded, Pixels, downscale, is_webp, look_for_edge, webp_to_jpeg};
pub use colour::{accent_from_rgba, frost_from_rgba, frost_scrim, look_from_rgba, readable, vivid};
pub(crate) use colour::{decode, valid_image_dimensions};
pub use disk::{disk_dir, forget_disk_index, prune_disk};
use disk::{
    disk_name, has_in_index, is_index_ready, read as read_disk, save, save_toast_jpeg,
    toast_jpeg_path,
};

// Logical sizes artwork is drawn at.
pub const ROW: u32 = 48;
pub const PLAYER: u32 = 64;
pub const TOP: u32 = 96;
pub const COMPACT_CARD: u32 = 120;
pub const CARD: u32 = 164;
pub const HEADER: u32 = 232;
pub const BANNER: u32 = 340;
pub const COVER: u32 = 560;
pub const AVATAR: u32 = 26;

/// Decoded artwork kept for reuse while Slint holds any on-screen refs on its own.
const CACHE_BUDGET: usize = 8 * 1024 * 1024;
/// Resting RAM floor kept by `trim_idle` after stale artwork drops out.
const IDLE_FLOOR: usize = 4 * 1024 * 1024;
/// Tighter budget while hidden, just enough for recent tray and mini-player art.
const HIDDEN_BUDGET: usize = 512 * 1024;
/// Bigger decoded art drops once unused past `LARGE_UNUSED_FOR`, even under budget.
const LARGE: usize = 256 * 1024;
const LARGE_UNUSED_FOR: Duration = Duration::from_secs(60);
/// Thumbnails are tiny over HTTP/2, so a page's worth can fetch widely in parallel.
const PARALLEL_FETCHES: usize = 16;
/// Highest canonical square artwork tier (640 px), derived without duplicating `api::convert`.
const TOP_TIER: u32 = crate::api::ARTWORK_TIERS[crate::api::ARTWORK_TIERS.len() - 1];
/// Low-concurrency lane so background prefetch never starves on-demand visible art.
const PREFETCH_SLOTS: usize = 4;
/// Global cap on concurrent blocking decode, downscale, and disk-tier tasks.
const DECODE_SLOTS: usize = 4;
/// Bounded negative cache so dead/404 thumbnails aren't re-fetched on every scroll-back.
const FAILED_CAP: usize = 256;
const FAILED_PERMANENT_TTL: Duration = Duration::from_secs(5 * 60);
const FAILED_TRANSIENT_TTL: Duration = Duration::from_secs(30);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(20);
/// Tighter timeout for background prefetch so slow origins never hog prefetch slots.
const PREFETCH_TIMEOUT: Duration = Duration::from_secs(3);
const COVER_LIMIT: usize = 16 << 20;
const TIER_KEYS_CAP: usize = 128;

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::new(Cache::default());
    /// Images being fetched, with whoever else is waiting for each.
    static PENDING: RefCell<HashMap<String, Vec<oneshot::Sender<Option<Image>>>>> =
        RefCell::new(HashMap::new());
    /// Hot scroll LRU mapping raw artwork URLs to their canonical cache keys.
    static TIER_KEYS: RefCell<crate::lru::LruCache<String, Arc<str>>> =
        RefCell::new(crate::lru::LruCache::new(TIER_KEYS_CAP));
    /// Window scale factor, so artwork decodes at the size it is drawn.
    static SCALE: Cell<f32> = const { Cell::new(1.0) };
}

pub fn set_scale(scale: f32) {
    SCALE.with(|s| s.set(scale.clamp(1.0, 4.0)));
}

/// Shrinks the cache to `HIDDEN_BUDGET` while hidden and lets it grow back once shown.
pub fn set_hidden(hidden: bool) {
    CACHE.with(|c| {
        let mut cache = c.borrow_mut();
        cache.budget = if hidden { HIDDEN_BUDGET } else { CACHE_BUDGET };
        cache.shrink();
        if hidden {
            cache.shrink_maps();
            TIER_KEYS.with(|keys| keys.borrow_mut().clear());
        }
    });
}

/// Drops artwork unused past `LARGE_UNUSED_FOR`, trims down to 4 MiB, and shrinks empty maps.
pub fn trim_idle() {
    CACHE.with(|c| c.borrow_mut().trim_idle(Instant::now()));
}

/// Drops `url` at every size, as a removed login's picture won't be asked for again.
pub fn evict(url: &str) {
    if url.is_empty() {
        return;
    }
    let canon = cache_canonical_key(url);
    clear_failed_for(&canon);
    CACHE.with(|c| {
        let mut cache = c.borrow_mut();
        for tier in crate::api::ARTWORK_TIERS {
            cache.remove(&square_key(&canon, tier));
        }
    });
}

fn image_bytes(image: &Image) -> usize {
    let size = image.size();
    size.width as usize * size.height as usize * 4
}

// Shrinks empty or sparse maps with hysteresis so idle trims reclaim table slack without thrashing.
fn shrink_map<K: Eq + std::hash::Hash, V>(map: &mut HashMap<K, V>) {
    if map.is_empty() || (map.capacity() > 16 && map.len() * 4 <= map.capacity()) {
        map.shrink_to_fit();
    }
}

#[derive(Default)]
struct Backdrops {
    player: Option<Image>,
    header: Option<Image>,
}

impl Backdrops {
    fn get(&self, edge: u32) -> Option<&Image> {
        match edge {
            PLAYER => self.player.as_ref(),
            HEADER => self.header.as_ref(),
            _ => None,
        }
    }

    fn set(&mut self, edge: u32, image: Image) -> Option<Image> {
        match edge {
            PLAYER => self.player.replace(image),
            HEADER => self.header.replace(image),
            _ => None,
        }
    }

    fn bytes(&self) -> usize {
        self.player.as_ref().map_or(0, image_bytes) + self.header.as_ref().map_or(0, image_bytes)
    }
}

struct Cache {
    images: HashMap<String, Cached>,
    accents: HashMap<String, Color>,
    backdrops: HashMap<String, Backdrops>,
    bytes: usize,
    budget: usize,
    large_count: usize,
    large_bytes: usize,
    /// Lower bound on the last use of any large entry, valid while `large_count > 0`.
    oldest_large: Instant,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            images: HashMap::new(),
            accents: HashMap::new(),
            backdrops: HashMap::new(),
            bytes: 0,
            budget: CACHE_BUDGET,
            large_count: 0,
            large_bytes: 0,
            oldest_large: Instant::now(),
        }
    }
}

struct Cached {
    image: Image,
    bytes: usize,
    used: Instant,
}

impl Cache {
    /// Marks `key` as just used, so eviction keeps it longest.
    fn used(&mut self, key: &str, now: Instant) -> Option<&Image> {
        let entry = self.images.get_mut(key)?;
        entry.used = now;
        Some(&entry.image)
    }

    /// Finds any already-decoded larger square tier for `canonical` without
    /// refreshing its recency timestamp.
    fn larger_cached(&self, canonical: &str, tier: u32) -> Option<Image> {
        larger_tiers(tier)
            .find_map(|larger| self.images.get(&square_key(canonical, larger)))
            .map(|entry| entry.image.clone())
    }

    /// Finds an already-cached adjacent larger tier (`<= tier * 3 / 2`) that can be
    /// reused directly with zero resize and zero extra cache slot.
    fn adjacent_larger_key(&self, canonical: &str, tier: u32) -> Option<String> {
        let max_tier = tier.saturating_mul(3) / 2;
        larger_tiers(tier)
            .take_while(|&candidate| candidate <= max_tier)
            .map(|candidate| square_key(canonical, candidate))
            .find(|k| self.images.contains_key(k))
    }

    fn set_backdrop(&mut self, key: String, edge: u32, image: Image) {
        if !matches!(edge, PLAYER | HEADER) {
            return;
        }
        let added = image_bytes(&image);
        let old = self.backdrops.entry(key).or_default().set(edge, image);
        self.bytes = self
            .bytes
            .saturating_add(added)
            .saturating_sub(old.as_ref().map_or(0, image_bytes));
    }

    // True when a plain edge decoded this tier first, so `PLAYER` or `HEADER` lacks its look.
    fn needs_look(&self, key: &str, edge: u32) -> bool {
        let need_accent =
            matches!(edge, PLAYER | HEADER | BANNER) && !self.accents.contains_key(key);
        let need_backdrop = matches!(edge, PLAYER | HEADER)
            && self.backdrops.get(key).and_then(|b| b.get(edge)).is_none();
        (need_accent || need_backdrop) && self.images.contains_key(key)
    }

    fn set_look(
        &mut self,
        key: &str,
        edge: u32,
        (accent, backdrop): (Option<Color>, Option<Pixels>),
    ) {
        if let Some(accent) = accent {
            self.accents.insert(key.to_owned(), accent);
        }
        if let Some(backdrop) = backdrop {
            self.set_backdrop(
                key.to_owned(),
                edge,
                Image::from_rgba8_premultiplied(backdrop),
            );
        }
    }

    fn insert(&mut self, key: String, image: Image, now: Instant) {
        let bytes = image_bytes(&image);
        self.bytes += bytes;
        if bytes >= LARGE {
            if self.large_count == 0 {
                self.oldest_large = now;
            }
            self.large_count += 1;
            self.large_bytes += bytes;
        }
        let entry = Cached {
            image,
            bytes,
            used: now,
        };
        if let Some(old) = self.images.insert(key, entry) {
            self.bytes = self.bytes.saturating_sub(old.bytes);
            if old.bytes >= LARGE {
                self.large_count = self.large_count.saturating_sub(1);
                self.large_bytes = self.large_bytes.saturating_sub(old.bytes);
            }
        }
        // A single fresh cover can coexist with hundreds of thumbnail inserts.
        // Hits and removals can only move the first possible expiry later.
        if self.large_count > 0 && now.duration_since(self.oldest_large) > LARGE_UNUSED_FOR {
            let mut oldest = now;
            self.evict(|e| {
                if e.bytes < LARGE {
                    return false;
                }
                if now.duration_since(e.used) > LARGE_UNUSED_FOR {
                    return true;
                }
                oldest = oldest.min(e.used);
                false
            });
            self.oldest_large = oldest;
        }
        self.shrink();
    }

    fn remove(&mut self, key: &str) {
        if let Some(old) = self.images.remove(key) {
            self.bytes = self.bytes.saturating_sub(old.bytes);
            if old.bytes >= LARGE {
                self.large_count = self.large_count.saturating_sub(1);
                self.large_bytes = self.large_bytes.saturating_sub(old.bytes);
            }
        }
        self.accents.remove(key);
        if let Some(old) = self.backdrops.remove(key) {
            self.bytes = self.bytes.saturating_sub(old.bytes());
        }
    }

    /// Drops LRU images down to 7/8 of budget once over, sorting only when eviction runs.
    fn shrink(&mut self) {
        self.shrink_to(self.budget, self.budget / 8 * 7);
    }

    fn trim_idle(&mut self, now: Instant) {
        self.evict(|e| now.duration_since(e.used) > LARGE_UNUSED_FOR);
        let floor = IDLE_FLOOR.min(self.budget);
        self.shrink_to(floor, floor);
        self.shrink_maps();
    }

    fn shrink_maps(&mut self) {
        shrink_map(&mut self.images);
        shrink_map(&mut self.accents);
        shrink_map(&mut self.backdrops);
    }

    fn shrink_to(&mut self, trigger: usize, target: usize) {
        if self.bytes <= trigger {
            return;
        }
        // When small thumbnails coexist with large art (banners/covers), cap large art at
        // half the budget first so one banner never evicts hundreds of small thumbnails.
        let large_cap = self.budget / 2;
        if self.large_count > 1
            && self.large_bytes > large_cap
            && self.images.len() > self.large_count
        {
            let mut large_ages: Vec<_> = self
                .images
                .iter()
                .filter(|(_, e)| e.bytes >= LARGE)
                .map(|(key, e)| {
                    (
                        e.used,
                        e.bytes,
                        e.bytes + self.backdrops.get(key).map_or(0, Backdrops::bytes),
                    )
                })
                .collect();
            large_ages.sort_unstable_by_key(|&(used, ..)| used);
            let mut rem_bytes = self.bytes;
            let mut rem_large = self.large_bytes;
            let mut cutoff = None;
            for (used, lbytes, total_bytes) in large_ages {
                if rem_bytes <= target || rem_large <= large_cap {
                    break;
                }
                rem_bytes = rem_bytes.saturating_sub(total_bytes);
                rem_large = rem_large.saturating_sub(lbytes);
                cutoff = Some(used);
            }
            if let Some(cutoff) = cutoff {
                self.evict(|e| e.bytes >= LARGE && e.used <= cutoff);
            }
        }
        if self.bytes <= target {
            return;
        }
        let mut ages: Vec<_> = self
            .images
            .iter()
            .map(|(key, e)| {
                (
                    e.used,
                    e.bytes + self.backdrops.get(key).map_or(0, Backdrops::bytes),
                )
            })
            .collect();
        ages.sort_unstable_by_key(|&(used, _)| used);
        let mut excess = self.bytes - target;
        let cutoff = ages.into_iter().find_map(|(used, bytes)| {
            excess = excess.saturating_sub(bytes);
            (excess == 0).then_some(used)
        });
        if let Some(cutoff) = cutoff {
            self.evict(|e| e.used <= cutoff);
        }
    }

    /// Drops every image `stale` picks, with its accent and backdrop.
    fn evict(&mut self, mut stale: impl FnMut(&Cached) -> bool) {
        let Self {
            images,
            accents,
            backdrops,
            bytes,
            large_count,
            large_bytes,
            ..
        } = self;
        images.retain(|key, e| {
            if !stale(e) {
                return true;
            }
            *bytes = bytes.saturating_sub(e.bytes);
            if e.bytes >= LARGE {
                *large_count = large_count.saturating_sub(1);
                *large_bytes = large_bytes.saturating_sub(e.bytes);
            }
            accents.remove(key);
            if let Some(removed) = backdrops.remove(key) {
                *bytes = bytes.saturating_sub(removed.bytes());
            }
            false
        });
    }
}

/// Song rows ask once on screen, after a page's cards are queued, so they
/// get their own downloads rather than wait behind every card.
fn permits(edge: u32) -> &'static Arc<Semaphore> {
    static ROWS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    static OTHERS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    let pool = if edge == ROW { &ROWS } else { &OTHERS };
    pool.get_or_init(|| Arc::new(Semaphore::new(PARALLEL_FETCHES)))
}

fn prefetch_permits() -> &'static Arc<Semaphore> {
    static PREFETCH: OnceLock<Arc<Semaphore>> = OnceLock::new();
    PREFETCH.get_or_init(|| Arc::new(Semaphore::new(PREFETCH_SLOTS)))
}

fn decode_permits() -> &'static Arc<Semaphore> {
    static DECODE: OnceLock<Arc<Semaphore>> = OnceLock::new();
    DECODE.get_or_init(|| Arc::new(Semaphore::new(DECODE_SLOTS)))
}

pub(crate) async fn acquire_decode_slot() -> Option<OwnedSemaphorePermit> {
    Arc::clone(decode_permits()).acquire_owned().await.ok()
}

// Keep the actual variant alongside its bytes. A smaller tier may be waiting on a
// larger one, or the prefetch may already have fallen back to JPEG.
struct Downloaded {
    url: String,
    bytes: Vec<u8>,
}

// Closing the channel without publishing a result wakes waiters on failure or abort.
type InFlightPayload = Option<Arc<Downloaded>>;
type InFlightEntry = (u32, watch::Receiver<InFlightPayload>);
type Flights = HashMap<Arc<str>, Vec<InFlightEntry>>;

// A download can start and finish between a disk miss and a claim. Use
// bounded counters so unrelated writes rarely force another disk probe.
fn finished_writes(key: &str) -> &'static AtomicU64 {
    use std::hash::{DefaultHasher, Hasher};
    static COUNTERS: [AtomicU64; 256] = [const { AtomicU64::new(0) }; 256];
    let mut hash = DefaultHasher::new();
    hash.write(key.as_bytes());
    &COUNTERS[hash.finish() as usize % COUNTERS.len()]
}

fn in_flight() -> &'static Mutex<Flights> {
    static IN_FLIGHT: OnceLock<Mutex<Flights>> = OnceLock::new();
    IN_FLIGHT.get_or_init(Default::default)
}

fn subscribe(map: &Flights, key: &str, tier: u32) -> Option<watch::Receiver<InFlightPayload>> {
    map.get(key)?
        .iter()
        .find(|(size, _)| *size >= tier)
        .map(|(_, rx)| rx.clone())
}

fn subscribe_in_flight(key: &str, tier: u32) -> Option<watch::Receiver<InFlightPayload>> {
    let map = in_flight().lock().unwrap_or_else(PoisonError::into_inner);
    subscribe(&map, key, tier)
}

/// Remove only our tier. A larger request can finish before a smaller one.
struct InFlightGuard {
    key: Arc<str>,
    tier: u32,
    tx: watch::Sender<InFlightPayload>,
}

impl InFlightGuard {
    fn finish(&self, image: Arc<Downloaded>) {
        let _ = self.tx.send(Some(image));
    }

    async fn publish_and_save(
        self,
        image: Arc<Downloaded>,
        write: impl FnOnce(&Downloaded) + Send + 'static,
    ) {
        self.finish(Arc::clone(&image));
        // Aborting the async prefetch cannot stop a running disk write. Keep
        // the claim and its sender alive until the blocking job itself exits.
        let _ = tokio::task::spawn_blocking(move || {
            write(&image);
            finished_writes(&self.key).fetch_add(1, Ordering::Release);
        })
        .await;
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut map = in_flight().lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entries) = map.get_mut(&self.key) {
            entries.retain(|(tier, _)| *tier != self.tier);
            if entries.is_empty() {
                map.remove(&self.key);
            }
        }
    }
}

enum Claim {
    Owned(InFlightGuard),
    Wait(watch::Receiver<InFlightPayload>),
}

/// Join an equal or larger download and decode its shared bytes, or claim the larger tier.
fn claim_in_flight(key: &str, tier: u32) -> Claim {
    let mut map = in_flight().lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(rx) = subscribe(&map, key, tier) {
        return Claim::Wait(rx);
    }
    let (tx, rx) = watch::channel(None);
    let key = Arc::<str>::from(key);
    map.entry(key.clone()).or_default().push((tier, rx));
    Claim::Owned(InFlightGuard { key, tier, tx })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DownloadError {
    /// Format or missing-variant HTTP status where JPEG fallback is worthwhile.
    Fallback,
    /// Permanent client error where JPEG fallback would fail the same way.
    Permanent,
    /// Transient transport, timeout, rate-limit, or server error; never double-download.
    Transient,
}

fn classify_http_error(status: reqwest::StatusCode) -> DownloadError {
    match status.as_u16() {
        400 | 404 | 406 | 415 => DownloadError::Fallback,
        408 | 429 => DownloadError::Transient,
        _ if status.is_client_error() => DownloadError::Permanent,
        _ => DownloadError::Transient,
    }
}

fn failed_cache() -> &'static Mutex<HashMap<String, (Instant, DownloadError)>> {
    static FAILED: OnceLock<Mutex<HashMap<String, (Instant, DownloadError)>>> = OnceLock::new();
    FAILED.get_or_init(Default::default)
}

/// Only retain failures until the affected variant can be tried again.
fn failure_state(req_url: &str) -> Option<(Instant, DownloadError)> {
    let now = Instant::now();
    let mut map = failed_cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    match map.get(req_url) {
        Some(&entry) if now < entry.0 => Some(entry),
        Some(_) => {
            map.remove(req_url);
            None
        }
        None => None,
    }
}

fn record_failed(req_url: &str, err: DownloadError) {
    let now = Instant::now();
    let ttl = match err {
        DownloadError::Transient => FAILED_TRANSIENT_TTL,
        DownloadError::Fallback | DownloadError::Permanent => FAILED_PERMANENT_TTL,
    };
    let mut map = failed_cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if map.len() >= FAILED_CAP && !map.contains_key(req_url) {
        map.retain(|_, &mut (until, _)| now < until);
        if map.len() >= FAILED_CAP
            && let Some(oldest) = map
                .iter()
                .min_by_key(|(_, (until, _))| *until)
                .map(|(k, _)| k.clone())
        {
            map.remove(&oldest);
        }
    }
    map.insert(req_url.to_owned(), (now + ttl, err));
}

fn clear_failed_for(canon: &str) {
    let mut map = failed_cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    map.retain(|req_url, _| &*cache_canonical_key(req_url) != canon);
}

/// Returns a cached image without fetching. `edge` is in logical pixels.
/// None while its look is missing, so callers go through `load`, which works it out off-thread.
pub fn cached(url: &str, edge: u32) -> Option<Image> {
    let pixels = physical(edge);
    let canon = cache_canonical_key(url);
    let key = key_for_canon(&canon, edge, pixels);
    let now = Instant::now();
    CACHE.with(|c| {
        let mut cache = c.borrow_mut();
        if cache.images.contains_key(&key) {
            if cache.needs_look(&key, edge) {
                return None;
            }
            return cache.used(&key, now).cloned();
        }
        if edge != BANNER {
            let tier = crate::api::snap_artwork_tier(pixels);
            if let Some(adj_key) = cache.adjacent_larger_key(&canon, tier) {
                if cache.needs_look(&adj_key, edge) {
                    return None;
                }
                return cache.used(&adj_key, now).cloned();
            }
        }
        None
    })
}

fn cached_key(key: &str) -> Option<Image> {
    CACHE.with(|c| c.borrow_mut().used(key, Instant::now()).cloned())
}

/// The cached artwork for `url`, or an empty image, which the UI shows as a
/// placeholder until it loads.
pub fn cached_or_empty(url: Option<&str>, edge: u32) -> Image {
    url.and_then(|url| cached_key(&key_for(url, edge, physical(edge))))
        .unwrap_or_default()
}

/// Reads the largest already-cached cover bytes from disk for Windows SMTC,
/// transcoding WebP to JPEG locally when needed so WIC always decodes it.
pub fn cached_bytes(url: &str) -> Option<Vec<u8>> {
    let bytes = std::fs::read(cached_file_raw(url)?)
        .ok()
        .filter(|bytes| !bytes.is_empty())?;
    if is_webp(&bytes) {
        webp_to_jpeg(&bytes)
    } else {
        Some(bytes)
    }
}

/// The largest already-cached cover file on disk, for Windows Toast notifications.
/// WebP entries are transcoded to a per-artwork JPEG copy so WIC never fails silently.
pub fn cached_file(url: &str) -> Option<PathBuf> {
    let path = cached_file_raw(url)?;
    if !file_is_webp(&path) {
        return Some(path);
    }
    let dir = disk_dir();
    let existing = toast_jpeg_path(dir, url);
    if existing.is_file() {
        return Some(existing);
    }
    let bytes = std::fs::read(&path).ok()?;
    let jpeg = webp_to_jpeg(&bytes)?;
    save_toast_jpeg(dir, url, &jpeg)
}

/// Reads cached cover bytes for offline downloads (`downloads.rs`), checking exact URL
/// and falling back to our cached 640 px tier so 544 px download covers don't re-fetch.
pub(crate) fn read_cached(url: &str) -> Option<Vec<u8>> {
    read_cached_in(disk_dir(), url)
}

fn read_cached_in(dir: &Path, url: &str) -> Option<Vec<u8>> {
    if url.is_empty() {
        return None;
    }
    let bytes = read_disk(dir, &disk_cache_key(url))
        .filter(|b| !b.is_empty())
        .or_else(|| {
            if is_fife_rewritable(url) {
                let (webp, jpeg) = tier_urls(url, TOP_TIER);
                read_disk(dir, &webp)
                    .or_else(|| jpeg.as_deref().and_then(|j| read_disk(dir, j)))
                    .filter(|b| !b.is_empty())
            } else {
                cached_file_in(dir, url)
                    .and_then(|p| std::fs::read(p).ok())
                    .filter(|b| !b.is_empty())
            }
        })?;
    valid_image_dimensions(&bytes)?;
    if is_webp(&bytes) {
        webp_to_jpeg(&bytes)
    } else {
        Some(bytes)
    }
}

fn wait_in_flight_blocking(mut rx: watch::Receiver<InFlightPayload>) -> Option<Arc<Downloaded>> {
    if let Some(image) = rx.borrow().clone() {
        return Some(image);
    }
    let wait = async move {
        tokio::time::timeout(DOWNLOAD_TIMEOUT, rx.wait_for(Option::is_some))
            .await
            .ok()?
            .ok()?
            .clone()
    };
    if let Ok(handle) = Handle::try_current() {
        handle.block_on(wait)
    } else {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .ok()?
            .block_on(wait)
    }
}

fn normalise_cover_bytes(bytes: &[u8]) -> Option<Vec<u8>> {
    valid_image_dimensions(bytes)?;
    if is_webp(bytes) {
        webp_to_jpeg(bytes)
    } else {
        Some(bytes.to_vec())
    }
}

/// Joins an active equal-or-larger artwork download or fetches cover bytes synchronously
/// with a 16 MiB cap and completeness check, transcoding WebP to JPEG for Windows downloads.
pub(crate) fn fetch_or_join_bytes(url: &str) -> Option<Vec<u8>> {
    if url.is_empty() || !crate::http::allowed(url) {
        return None;
    }
    let canon = cache_canonical_key(url);
    let (flight_key, flight_tier) = flight_key_and_tier(url, &canon, COVER, TOP_TIER);
    if let Some(rx) = subscribe_in_flight(&flight_key, flight_tier)
        && let Some(image) = wait_in_flight_blocking(rx)
        && let Some(bytes) = normalise_cover_bytes(&image.bytes)
    {
        return Some(bytes);
    }
    if let Some(bytes) = read_cached(url) {
        return Some(bytes);
    }
    let request = crate::http::blocking_client()
        .get(url)
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .timeout(DOWNLOAD_TIMEOUT);
    let response = crate::http::send_sync(request)
        .and_then(crate::http::SyncResponse::error_for_status)
        .map_err(|e| log::debug!("could not fetch a cover: {}", e.without_url()))
        .ok()?;
    if response
        .content_length()
        .is_some_and(|len| len > COVER_LIMIT as u64)
    {
        return None;
    }
    let mut bytes = Vec::with_capacity(
        response
            .content_length()
            .and_then(|n| usize::try_from(n).ok())
            .map_or(0, |n| n.min(COVER_LIMIT)),
    );
    response
        .take(COVER_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > COVER_LIMIT {
        return None;
    }
    normalise_cover_bytes(&bytes)
}

/// Removes duplicate artwork cache entries once a download owns the cover file on disk.
pub(crate) fn evict_disk_entry(url: &str) {
    evict_disk_entry_in(disk_dir(), url);
}

fn evict_disk_entry_in(dir: &Path, url: &str) {
    if url.is_empty() {
        return;
    }
    let drop_key = |candidate: &str| {
        let key = disk_cache_key(candidate);
        if has_in_index(dir, &key) == Some(false) {
            return;
        }
        if let Some((bytes, hash)) = disk::read_entry(dir, &key) {
            disk::discard_broken(dir, hash, &bytes);
        }
    };
    drop_key(url);
    if is_fife_rewritable(url) {
        let (webp, jpeg) = tier_urls(url, TOP_TIER);
        drop_key(&webp);
        if let Some(jpeg) = jpeg.as_deref() {
            drop_key(jpeg);
        }
    } else if let Some(webp) = ytimg_webp_url(url, TOP_TIER) {
        drop_key(&webp);
    }
}

fn file_is_webp(path: &Path) -> bool {
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut head = [0u8; 12];
    file.read_exact(&mut head).is_ok() && is_webp(&head)
}

fn cached_file_raw(url: &str) -> Option<PathBuf> {
    if url.is_empty() || crate::local::owns(Path::new(url)) {
        return None;
    }
    if let Some(file) = crate::downloads::cover(url) {
        return Some(file);
    }
    cached_file_in(disk_dir(), url)
}

/// Rewrites a Google FIFE `-l80-rj` JPEG URL to WebP (`-l80-rw`).
fn fife_webp(jpeg_url: &str) -> Option<String> {
    let stem = jpeg_url.strip_suffix("-l80-rj")?;
    Some(format!("{stem}-l80-rw"))
}

fn ytimg_variant(url: &str) -> Option<(&str, &str)> {
    let rest = url
        .strip_prefix("https:")
        .unwrap_or(url)
        .strip_prefix("//i.ytimg.com/vi/")?;
    // Leave signed `?sqp=...&rs=...` URLs intact so we never break HMAC signatures or crops.
    if rest.contains(['?', '#']) {
        return None;
    }
    let (id, file) = rest.split_once('/')?;
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    let name = file.strip_suffix(".jpg")?;
    if !matches!(
        name,
        "default" | "mqdefault" | "hqdefault" | "sddefault" | "maxresdefault"
    ) {
        return None;
    }
    Some((id, name))
}

fn ytimg_uses_smaller_variant(name: &str, target: u32) -> bool {
    // `mqdefault.webp` is 320x180 (180 px square after crop), so keep it to <= 96 px tiers.
    target <= 96 && matches!(name, "hqdefault" | "sddefault" | "maxresdefault")
}

fn ytimg_webp_url(url: &str, target: u32) -> Option<String> {
    let (id, name) = ytimg_variant(url)?;
    let chosen = if ytimg_uses_smaller_variant(name, target) {
        "mqdefault"
    } else {
        name
    };
    Some(format!("https://i.ytimg.com/vi_webp/{id}/{chosen}.webp"))
}

/// Strips YouTube's rotating `rs=` signature parameter from `i.ytimg.com` cache keys while
/// keeping `sqp=` crop parameters intact, so signature rotation doesn't bust our caches.
fn strip_ytimg_rs(url: &str) -> Cow<'_, str> {
    if !url.starts_with("https://i.ytimg.com/") {
        return Cow::Borrowed(url);
    }
    let (without_frag, frag) = match url.split_once('#') {
        Some((before, after)) => (before, Some(after)),
        None => (url, None),
    };
    let Some((base, query)) = without_frag.split_once('?') else {
        return Cow::Borrowed(url);
    };
    if !query
        .split('&')
        .any(|part| part.split_once('=').is_some_and(|(k, _)| k == "rs") || part == "rs")
    {
        return Cow::Borrowed(url);
    }
    let mut out = String::with_capacity(url.len());
    out.push_str(base);
    let mut first = true;
    for part in query.split('&') {
        if part.is_empty() {
            continue;
        }
        let key = part.split_once('=').map_or(part, |(k, _)| k);
        if key == "rs" {
            continue;
        }
        out.push(if first { '?' } else { '&' });
        out.push_str(part);
        first = false;
    }
    if let Some(frag) = frag {
        out.push('#');
        out.push_str(frag);
    }
    Cow::Owned(out)
}

fn cache_canonical_key(url: &str) -> Arc<str> {
    TIER_KEYS.with(|keys| {
        let mut lru = keys.borrow_mut();
        if let Some(canon) = lru.get(url) {
            return Arc::clone(canon);
        }
        let canon = crate::api::canonical_key(url);
        let stripped = match strip_ytimg_rs(&canon) {
            Cow::Borrowed(_) => canon,
            Cow::Owned(stripped) => stripped,
        };
        let shared: Arc<str> = Arc::from(stripped);
        lru.set(url.to_owned(), Arc::clone(&shared));
        shared
    })
}

fn disk_cache_key(url: &str) -> Cow<'_, str> {
    strip_ytimg_rs(url)
}

/// Primary (WebP when supported) and optional JPEG fallback URLs for a square tier.
fn tier_urls(raw_url: &str, tier: u32) -> (String, Option<String>) {
    let jpeg = crate::api::resize_thumb(raw_url, tier);
    if let Some(webp) = fife_webp(&jpeg).or_else(|| ytimg_webp_url(&jpeg, tier)) {
        (webp, Some(jpeg))
    } else {
        (jpeg, None)
    }
}

fn cached_file_in(dir: &Path, url: &str) -> Option<PathBuf> {
    if url.is_empty() {
        return None;
    }
    // An index hit is still checked, as a clear in Settings can delete files behind it.
    let found = |candidate: &str| {
        let key = disk_cache_key(candidate);
        if has_in_index(dir, &key) == Some(false) {
            return None;
        }
        let file = dir.join(disk_name(&key));
        std::fs::metadata(&file)
            .is_ok_and(|meta| meta.len() > 0)
            .then_some(file)
    };
    if is_fife_rewritable(url) {
        for tier in crate::api::ARTWORK_TIERS.into_iter().rev() {
            let (primary, fallback) = tier_urls(url, tier);
            if let Some(file) = found(&primary) {
                return Some(file);
            }
            if let Some(fb) = fallback.as_deref()
                && let Some(file) = found(fb)
            {
                return Some(file);
            }
        }
        return found(url);
    }
    // Non-FIFE (e.g. `i.ytimg.com`): check highest WebP variant first, then small WebP, then raw.
    for tier in [TOP_TIER, crate::api::ARTWORK_TIERS[0]] {
        if let Some(webp) = ytimg_webp_url(url, tier)
            && let Some(file) = found(&webp)
        {
            return Some(file);
        }
    }
    found(url)
}

/// A colour from the artwork for backgrounds behind it, once loaded.
pub fn accent(url: &str, edge: u32) -> Option<Color> {
    let pixels = physical(edge);
    let canon = cache_canonical_key(url);
    let key = key_for_canon(&canon, edge, pixels);
    CACHE.with(|c| {
        let cache = c.borrow();
        if let Some(&color) = cache.accents.get(&key) {
            return Some(color);
        }
        if edge != BANNER {
            let tier = crate::api::snap_artwork_tier(pixels);
            if let Some(adj_key) = cache.adjacent_larger_key(&canon, tier) {
                return cache.accents.get(&adj_key).copied();
            }
        }
        None
    })
}

/// What is drawn behind artwork at `edge`, once loaded: the player's colours
/// where they sit, or a page header's blurred copy.
pub fn backdrop(url: &str, edge: u32) -> Option<Image> {
    let pixels = physical(edge);
    let canon = cache_canonical_key(url);
    let key = key_for_canon(&canon, edge, pixels);
    CACHE.with(|c| {
        let cache = c.borrow();
        if let Some(img) = cache.backdrops.get(&key).and_then(|b| b.get(edge)) {
            return Some(img.clone());
        }
        if edge != BANNER {
            let tier = crate::api::snap_artwork_tier(pixels);
            if let Some(adj_key) = cache.adjacent_larger_key(&canon, tier) {
                return cache
                    .backdrops
                    .get(&adj_key)
                    .and_then(|b| b.get(edge))
                    .cloned();
            }
        }
        None
    })
}

/// Rounds a banner dimension up to a 64 px step, clamped to `64..=2048`.
fn quantise_banner(pixels: u32) -> u32 {
    pixels.clamp(64, 2048).div_ceil(64) * 64
}

/// Quantised `(width, height)` for a banner drawn at `pixels` physical height.
fn banner_size(pixels: u32) -> (u32, u32) {
    (
        quantise_banner(pixels.saturating_mul(4)),
        quantise_banner(pixels),
    )
}

fn square_key(canonical: &str, tier: u32) -> String {
    format!("{tier}:{canonical}")
}

fn key_for_canon(canon: &str, edge: u32, pixels: u32) -> String {
    if edge == BANNER {
        let (w, h) = banner_size(pixels);
        format!("banner:{w}x{h}:{canon}")
    } else {
        square_key(canon, crate::api::snap_artwork_tier(pixels))
    }
}

fn key_for(url: &str, edge: u32, pixels: u32) -> String {
    key_for_canon(&cache_canonical_key(url), edge, pixels)
}

fn flight_key_and_tier(url: &str, canon: &str, edge: u32, pixels: u32) -> (String, u32) {
    if edge == BANNER {
        let (w, h) = banner_size(pixels);
        return (format!("banner:{w}x{h}:{canon}"), h);
    }
    // Share the bytes by source resolution. A video card and full player
    // usually fetch the very same WebP even when the card asks first.
    let tier = crate::api::snap_artwork_tier(pixels);
    let serves = if is_fife_rewritable(url) {
        tier
    } else if ytimg_variant(url).is_some_and(|(_, name)| ytimg_uses_smaller_variant(name, tier)) {
        96
    } else {
        u32::MAX
    };
    (canon.to_owned(), serves)
}

/// Larger canonical square tiers above `tier`, smallest first.
fn larger_tiers(tier: u32) -> impl Iterator<Item = u32> {
    crate::api::ARTWORK_TIERS
        .into_iter()
        .filter(move |&candidate| candidate > tier)
}

/// Primary (WebP when supported) and optional JPEG fallback URLs requested for `url`.
fn request_urls(url: &str, edge: u32, pixels: u32) -> (String, Option<String>) {
    if edge == BANNER {
        let (w, h) = banner_size(pixels);
        let jpeg = crate::api::cropped(url, w, h);
        if let Some(webp) = fife_webp(&jpeg) {
            (webp, Some(jpeg))
        } else {
            (jpeg, None)
        }
    } else {
        tier_urls(url, crate::api::snap_artwork_tier(pixels))
    }
}

#[cfg(test)]
fn request_url(url: &str, edge: u32, pixels: u32) -> String {
    request_urls(url, edge, pixels).0
}

fn physical(edge: u32) -> u32 {
    (edge as f32 * SCALE.with(Cell::get)).round() as u32
}

pub(crate) fn target_pixels(edge: u32) -> u32 {
    let pixels = physical(edge);
    if edge == BANNER {
        banner_size(pixels).1
    } else {
        crate::api::snap_artwork_tier(pixels)
    }
}

fn blocking_failure(req_url: &str, fallback_url: Option<&str>) -> Option<(Instant, DownloadError)> {
    match failure_state(req_url) {
        Some(failure @ (_, DownloadError::Fallback)) => match fallback_url {
            Some(fb) => failure_state(fb),
            None => Some(failure),
        },
        other => other,
    }
}

fn skip_failed(req_url: &str, fallback_url: Option<&str>) -> bool {
    blocking_failure(req_url, fallback_url).is_some()
}

/// A stationary shelf will not ask again. Retry once after a transient failure,
/// releasing the fetch/decode permits while waiting for the negative cache to expire.
pub(crate) async fn load_lazy(
    rt: &Handle,
    url: &str,
    edge: u32,
    wanted: impl Fn() -> bool,
    arm_retry: impl FnOnce() -> Option<oneshot::Receiver<()>>,
) -> Option<Image> {
    if let Some(image) = load(rt, url, edge, &wanted).await {
        return Some(image);
    }
    if !wanted() {
        return None;
    }
    let (primary, fallback) = request_urls(url, edge, physical(edge));
    let (until, DownloadError::Transient) = blocking_failure(&primary, fallback.as_deref())? else {
        return None;
    };
    let cancelled = arm_retry()?;
    // Slint polls this future on the UI thread, outside the Tokio runtime.
    let delay = {
        let _runtime = rt.enter();
        tokio::time::sleep_until(until.into())
    };
    tokio::select! {
        biased;
        _ = cancelled => return None,
        _ = delay => {}
    }
    if !wanted() {
        return None;
    }
    load(rt, url, edge, wanted).await
}

/// Share pending downloads on the UI thread and skip queued work once nobody wants it.
pub async fn load(
    rt: &Handle,
    url: &str,
    edge: u32,
    wanted: impl FnOnce() -> bool,
) -> Option<Image> {
    let pixels = physical(edge);
    let canon = cache_canonical_key(url);
    let key = key_for_canon(&canon, edge, pixels);
    if let Some(image) = cached_key(&key) {
        fill_look(rt, &key, edge, &image).await;
        return Some(image);
    }
    // Adjacent-tier RAM reuse: return a cached tier within 1.5x (96 for 64, 256 for 192,
    // 384 for 256) directly with zero resize and zero extra cache slot.
    if edge != BANNER {
        let tier = crate::api::snap_artwork_tier(pixels);
        if let Some((adj_key, image)) = CACHE.with(|c| {
            let mut cache = c.borrow_mut();
            let adj_key = cache.adjacent_larger_key(&canon, tier)?;
            let image = cache.used(&adj_key, Instant::now())?.clone();
            Some((adj_key, image))
        }) {
            fill_look(rt, &adj_key, edge, &image).await;
            return Some(image);
        }
    }
    let waiting = PENDING.with(|p| {
        let mut pending = p.borrow_mut();
        match pending.get_mut(&key) {
            Some(waiters) => {
                let (tx, rx) = oneshot::channel();
                waiters.push(tx);
                Some(rx)
            }
            None => {
                pending.insert(key.clone(), Vec::new());
                None
            }
        }
    });
    if let Some(rx) = waiting {
        // A plain edge sharing this tier may have fetched it without the look.
        let image = rx.await.ok().flatten()?;
        fill_look(rt, &key, edge, &image).await;
        return Some(image);
    }

    // Large single images skip the queue rather than wait behind thumbnails.
    // The permit is taken here so `wanted` is checked before downloading.
    let permit = if matches!(edge, PLAYER | HEADER | BANNER | COVER) {
        None
    } else {
        Arc::clone(permits(edge)).acquire_owned().await.ok()
    };
    let alone = PENDING.with(|p| p.borrow().get(&key).is_some_and(Vec::is_empty));
    let fetched = if alone && !wanted() {
        None
    } else if edge != BANNER
        && let Some(rgba) = {
            let tier = crate::api::snap_artwork_tier(pixels);
            CACHE
                .with(|c| c.borrow().larger_cached(&canon, tier))
                .and_then(|img| img.to_rgba8_premultiplied())
        }
    {
        // Reuse the larger in-memory tier locally instead of touching disk or wire.
        drop(permit);
        let tier = crate::api::snap_artwork_tier(pixels);
        match acquire_decode_slot().await {
            Some(slot) => rt
                .spawn_blocking(move || {
                    let _slot = slot;
                    downscale(&rgba, tier, edge)
                })
                .await
                .ok()
                .flatten(),
            None => None,
        }
    } else {
        fetch(rt, url.to_owned(), edge, pixels, permit).await
    };
    let image = fetched.map(|(buffer, accent, backdrop)| {
        let image = Image::from_rgba8_premultiplied(buffer);
        CACHE.with(|c| {
            let mut cache = c.borrow_mut();
            cache.set_look(&key, edge, (accent, backdrop));
            cache.insert(key.clone(), image.clone(), Instant::now());
        });
        image
    });
    let waiters = PENDING.with(|p| p.borrow_mut().remove(&key));
    for tx in waiters.into_iter().flatten() {
        let _ = tx.send(image.clone());
    }
    image
}

/// Works out the look a plain edge skipped for this tier, off the UI thread.
async fn fill_look(rt: &Handle, key: &str, edge: u32, image: &Image) {
    if !CACHE.with(|c| c.borrow().needs_look(key, edge)) {
        return;
    }
    let Some(rgba) = image.to_rgba8_premultiplied() else {
        return;
    };
    let Some(slot) = acquire_decode_slot().await else {
        return;
    };
    let look = rt.spawn_blocking(move || {
        let _slot = slot;
        look_for_edge(&rgba, edge)
    });
    if let Ok(Some(look)) = look.await {
        CACHE.with(|c| {
            let mut cache = c.borrow_mut();
            // Evicted meanwhile, so don't keep an orphan backdrop.
            if cache.images.contains_key(key) {
                cache.set_look(key, edge, look);
                cache.shrink();
            }
        });
    }
}

/// Probe exact variants first, then larger square tiers. Stop as soon as a
/// match is found so a normal hit builds no extra URLs.
fn find_disk_variant<T>(
    raw_url: &str,
    primary: &str,
    fallback: Option<&str>,
    edge: u32,
    target: u32,
    mut probe: impl FnMut(&str) -> Option<T>,
) -> Option<T> {
    if let Some(hit) = probe(primary).or_else(|| fallback.and_then(&mut probe)) {
        return Some(hit);
    }
    if edge == BANNER {
        return None;
    }
    if !is_fife_rewritable(raw_url) {
        return ytimg_webp_url(raw_url, TOP_TIER)
            .filter(|larger| larger != primary)
            .and_then(|larger| probe(&larger));
    }
    for tier in larger_tiers(target) {
        let (webp, jpeg) = tier_urls(raw_url, tier);
        if let Some(hit) = probe(&webp).or_else(|| jpeg.as_deref().and_then(&mut probe)) {
            return Some(hit);
        }
    }
    None
}

fn disk_has_tier(
    dir: &Path,
    raw_url: &str,
    req_url: &str,
    fallback_url: Option<&str>,
    edge: u32,
    target: u32,
) -> bool {
    find_disk_variant(raw_url, req_url, fallback_url, edge, target, |candidate| {
        let key = disk_cache_key(candidate);
        has_in_index(dir, &key)
            .unwrap_or_else(|| dir.join(disk_name(&key)).is_file())
            .then_some(())
    })
    .is_some()
}

/// Warms `url` at logical square `edge` into the disk cache using the prefetch lane,
/// returning `None` on a RAM hit, in-flight download, negative-cache hit, or disallowed host.
pub fn prefetch(rt: &Handle, url: &str, edge: u32) -> Option<AbortHandle> {
    let pixels = physical(edge);
    let tier = crate::api::snap_artwork_tier(pixels);
    let canon = cache_canonical_key(url);
    let key = square_key(&canon, tier);
    let in_ram = CACHE.with(|c| {
        let cache = c.borrow();
        cache.images.contains_key(&key) || cache.larger_cached(&canon, tier).is_some()
    });
    if in_ram || PENDING.with(|p| p.borrow().contains_key(&key)) {
        return None;
    }
    if crate::downloads::cover(url).is_some()
        || crate::local::owns(url.as_ref())
        || crate::platform::network::metered()
    {
        return None;
    }
    let (req_url, fallback_url) = tier_urls(url, tier);
    if !crate::http::allowed(&req_url) || skip_failed(&req_url, fallback_url.as_deref()) {
        return None;
    }
    let (flight_key, flight_tier) = flight_key_and_tier(url, &canon, edge, pixels);
    if subscribe_in_flight(&flight_key, flight_tier).is_some() {
        return None;
    }
    let raw_url = url.to_owned();
    let task = rt.spawn(async move {
        // Acquire the 4-slot prefetch lane before the shared pool so visible art keeps priority.
        let Ok(_prefetch_permit) = Arc::clone(prefetch_permits()).acquire_owned().await else {
            return;
        };
        // Neither an indexed hit nor a cold filesystem probe needs a visible
        // card slot. Repeat the probe if a writer finished while we queued.
        let mut urls = (raw_url, req_url, fallback_url);
        let writes = finished_writes(&flight_key);
        let (_other_permit, guard) = loop {
            let before = writes.load(Ordering::Acquire);
            let check_disk = move || {
                let (raw, primary, fallback) = &urls;
                let hit = disk_has_tier(disk_dir(), raw, primary, fallback.as_deref(), edge, tier);
                (!hit).then_some(urls)
            };
            let missing = if is_index_ready(disk_dir()) {
                check_disk()
            } else {
                tokio::task::spawn_blocking(check_disk).await.ok().flatten()
            };
            let Some(missing) = missing else { return };
            urls = missing;
            let Ok(permit) = Arc::clone(permits(CARD)).acquire_owned().await else {
                return;
            };
            if skip_failed(&urls.1, urls.2.as_deref()) {
                return;
            }
            let Claim::Owned(guard) = claim_in_flight(&flight_key, flight_tier) else {
                return;
            };
            if before == writes.load(Ordering::Acquire) {
                break (permit, guard);
            }
        };
        let (_, req_url, fallback_url) = urls;
        // Keep prefetch cheap. Only a visible consumer needs to decode the pixels.
        download_checked(
            guard,
            &req_url,
            fallback_url.as_deref(),
            |u| download_with_timeout(u, PREFETCH_TIMEOUT),
            |image| async move {
                tokio::task::spawn_blocking(move || valid_image_dimensions(&image.bytes))
                    .await
                    .ok()
                    .flatten()
            },
        )
        .await;
    });
    Some(task.abort_handle())
}

async fn read_disk_tier_bounded(
    dir: impl AsRef<Path> + Clone + Send + 'static,
    url: String,
    req_url: String,
    fallback_url: Option<String>,
    edge: u32,
    target: u32,
) -> Option<Decoded> {
    if is_index_ready(dir.as_ref())
        && !disk_has_tier(
            dir.as_ref(),
            &url,
            &req_url,
            fallback_url.as_deref(),
            edge,
            target,
        )
    {
        return None;
    }

    // Resume after a corrupt hit even when Windows won't let us delete it.
    // Keep the cursor and URLs on the worker, and only take a decode slot on a hit.
    let cache = dir.clone();
    let mut cursor = 0;
    let mut read_next = move || {
        let mut index = 0;
        find_disk_variant(
            &url,
            &req_url,
            fallback_url.as_deref(),
            edge,
            target,
            |candidate| {
                index += 1;
                if index <= cursor {
                    return None;
                }
                cursor = index;
                disk::read_entry(cache.as_ref(), &disk_cache_key(candidate))
            },
        )
    };
    loop {
        let (entry, resume) = tokio::task::spawn_blocking(move || (read_next(), read_next))
            .await
            .ok()?;
        let (bytes, hash) = entry?;
        let slot = acquire_decode_slot().await?;
        let cache = dir.clone();
        let decoded = tokio::task::spawn_blocking(move || {
            let decoded = decode(&bytes, target, edge);
            drop(slot);
            if decoded.is_none() {
                disk::discard_broken(cache.as_ref(), hash, &bytes);
            }
            decoded
        })
        .await
        .ok()?;
        if decoded.is_some() {
            return decoded;
        }
        read_next = resume;
    }
}

/// The artwork at `req_url`, capped so a misbehaving host can't balloon memory.
/// Classifies failures so only format or missing-variant statuses fall back to JPEG.
async fn download(req_url: &str) -> Result<Vec<u8>, DownloadError> {
    download_with_timeout(req_url, DOWNLOAD_TIMEOUT).await
}

async fn download_with_timeout(req_url: &str, timeout: Duration) -> Result<Vec<u8>, DownloadError> {
    let response = crate::http::client()
        .get(req_url)
        // Artwork is already compressed (WebP/JPEG/PNG); ask proxies not to re-encode it.
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .timeout(timeout)
        .send()
        .await
        .map_err(|err| {
            log::debug!(
                "artwork request failed (timeout={}, connect={})",
                err.is_timeout(),
                err.is_connect()
            );
            DownloadError::Transient
        })?;
    let status = response.status();
    if !status.is_success() {
        log::debug!("artwork request returned HTTP {status}");
        return Err(classify_http_error(status));
    }
    crate::http::body(response, COVER_LIMIT).await.map_err(|_| {
        log::debug!("could not read artwork response body");
        DownloadError::Transient
    })
}

/// Both prefetch and visible requests try at most one JPEG, only when the primary
/// variant is missing or invalid. The check runs off the UI thread in either case.
async fn download_checked<'a, T, Get, Check>(
    guard: InFlightGuard,
    primary: &'a str,
    fallback: Option<&'a str>,
    get: impl Fn(&'a str) -> Get,
    check: impl Fn(Arc<Downloaded>) -> Check,
) -> Option<T>
where
    Get: Future<Output = Result<Vec<u8>, DownloadError>>,
    Check: Future<Output = Option<T>>,
{
    for url in std::iter::once(primary).chain(fallback) {
        if url != primary && !crate::http::allowed(url) {
            return None;
        }
        if let Some((_, error)) = failure_state(url) {
            if error == DownloadError::Fallback {
                continue;
            }
            return None;
        }
        let error = match get(url).await {
            Ok(bytes) => {
                let image = Arc::new(Downloaded {
                    url: url.to_owned(),
                    bytes,
                });
                if let Some(result) = check(Arc::clone(&image)).await {
                    guard
                        .publish_and_save(image, |image| {
                            save(disk_dir(), &disk_cache_key(&image.url), &image.bytes);
                        })
                        .await;
                    return Some(result);
                }
                DownloadError::Fallback
            }
            Err(error) => error,
        };
        record_failed(url, error);
        if error != DownloadError::Fallback {
            break;
        }
    }
    None
}

async fn decode_download(image: Arc<Downloaded>, target: u32, edge: u32) -> Option<Decoded> {
    let slot = acquire_decode_slot().await?;
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        decode(&image.bytes, target, edge)
    })
    .await
    .ok()?
}

/// A cancelled prefetch releases its claim before waking us. Reclaim or join
/// the next owner, even if another waiter got there first.
async fn shared_artwork<'a, Get, DiskRead>(
    (key, tier): (&str, u32),
    primary: &'a str,
    fallback: Option<&'a str>,
    target: u32,
    edge: u32,
    mut disk: impl FnMut() -> DiskRead,
    get: impl Fn(&'a str) -> Get,
) -> Option<Decoded>
where
    Get: Future<Output = Result<Vec<u8>, DownloadError>>,
    DiskRead: Future<Output = Option<Decoded>>,
{
    // Keep an existing publisher's bytes across a racing disk miss, without
    // registering a download for a warm hit or a request on cooldown.
    let writes = finished_writes(key);
    let before = writes.load(Ordering::Acquire);
    let mut subscribed = subscribe_in_flight(key, tier);
    if let Some(decoded) = disk().await {
        return Some(decoded);
    }
    loop {
        let claim = if let Some(rx) = subscribed.take() {
            Claim::Wait(rx)
        } else if skip_failed(primary, fallback) {
            return None;
        } else {
            claim_in_flight(key, tier)
        };
        match claim {
            Claim::Owned(guard) => {
                if before != writes.load(Ordering::Acquire)
                    && let Some(decoded) = disk().await
                {
                    return Some(decoded);
                }
                return download_checked(guard, primary, fallback, get, |image| {
                    decode_download(image, target, edge)
                })
                .await;
            }
            Claim::Wait(mut rx) => {
                let shared = rx
                    .wait_for(Option::is_some)
                    .await
                    .ok()
                    .and_then(|v| v.clone());
                if let Some(image) = shared {
                    if let Some(decoded) = decode_download(Arc::clone(&image), target, edge).await {
                        return Some(decoded);
                    }
                    // A header can be valid even when the compressed pixels are corrupt.
                    // Wait for the writer to release this claim before requesting the fallback.
                    record_failed(&image.url, DownloadError::Fallback);
                    let _ = rx.changed().await;
                    let _ = tokio::task::spawn_blocking(move || {
                        let hash = disk::disk_hash(&disk_cache_key(&image.url));
                        disk::discard_broken(disk_dir(), hash, &image.bytes);
                    })
                    .await;
                }
            }
        }
    }
}

async fn fetch(
    rt: &Handle,
    url: String,
    edge: u32,
    pixels: u32,
    permit: Option<OwnedSemaphorePermit>,
) -> Option<Decoded> {
    let target = if edge == BANNER {
        banner_size(pixels).1
    } else {
        crate::api::snap_artwork_tier(pixels)
    };
    // Local or downloaded covers skip the remote host check below.
    let file = crate::downloads::cover(&url)
        .or_else(|| crate::local::owns(url.as_ref()).then(|| url.clone().into()));
    if let Some(file) = file {
        // Local embedded art can be huge before scaling, so decode only one file at a time.
        static FILES: OnceLock<Arc<Semaphore>> = OnceLock::new();
        let files = FILES.get_or_init(|| Arc::new(Semaphore::new(1)));
        let decoding = Arc::clone(files).acquire_owned().await.ok()?;
        let slot = acquire_decode_slot().await?;
        return rt
            .spawn_blocking(move || {
                let _permits = (permit, decoding, slot);
                decode(&crate::local::artwork(&file)?, target, edge)
            })
            .await
            .ok()?;
    }
    let (req_url, fallback_url) = request_urls(&url, edge, pixels);
    if !crate::http::allowed(&req_url) {
        log::debug!("skipped artwork from a host YouTube does not use");
        return None;
    }
    let canon = cache_canonical_key(&url);
    let (flight_key, flight_tier) = flight_key_and_tier(&url, &canon, edge, pixels);
    rt.spawn(async move {
        let _permit = permit;
        let disk = || {
            read_disk_tier_bounded(
                disk_dir(),
                url.clone(),
                req_url.clone(),
                fallback_url.clone(),
                edge,
                target,
            )
        };
        shared_artwork(
            (&flight_key, flight_tier),
            &req_url,
            fallback_url.as_deref(),
            target,
            edge,
            disk,
            download,
        )
        .await
    })
    .await
    .ok()?
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::SharedPixelBuffer;

    fn blank(edge: u32) -> Image {
        Image::from_rgba8(SharedPixelBuffer::new(edge, edge))
    }

    // What `fill_look` does, minus the blocking pool.
    fn fill(cache: &mut Cache, key: &str, edge: u32) {
        let rgba = cache.images[key].image.to_rgba8().unwrap();
        cache.set_look(key, edge, look_for_edge(&rgba, edge).unwrap());
        cache.shrink();
    }

    #[test]
    fn evicts_the_least_recently_used() {
        let mut cache = Cache::default();
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        // Eight 1 MiB images fill the 8 MiB budget exactly.
        for i in 0..8 {
            cache.insert(i.to_string(), blank(512), at(i));
        }
        cache.insert("7".into(), blank(512), at(7));
        assert_eq!(cache.bytes, CACHE_BUDGET, "a key put in again counts once");
        assert!(cache.used("0", at(8)).is_some());
        cache.accents.insert("1".into(), Color::default());
        cache.set_backdrop("1".into(), PLAYER, blank(4));
        assert_eq!(cache.bytes, CACHE_BUDGET + 4 * 4 * 4);
        cache.insert("8".into(), blank(512), at(9));
        assert!(cache.images.contains_key("0"), "used most recently but one");
        assert!(!cache.images.contains_key("1"), "the least recently used");
        assert!(
            !cache.images.contains_key("2"),
            "down to the low-water mark"
        );
        assert!(cache.images.contains_key("3"));
        assert!(!cache.accents.contains_key("1") && !cache.backdrops.contains_key("1"));
        assert_eq!(cache.bytes, CACHE_BUDGET / 8 * 7);
    }

    #[test]
    fn keeps_little_while_hidden() {
        let mut cache = Cache::default();
        let start = Instant::now();
        // 256 KiB each, at 256 by 256.
        for i in 0..8 {
            cache.insert(i.to_string(), blank(256), start + Duration::from_secs(i));
        }
        cache.budget = HIDDEN_BUDGET;
        cache.shrink();
        let kept: Vec<_> = (0..8)
            .filter(|i| cache.images.contains_key(&i.to_string()))
            .collect();
        assert_eq!(kept, [7], "the latest, within 7/8 of 512 KiB");
        cache.budget = CACHE_BUDGET;
        cache.insert("8".into(), blank(256), start + Duration::from_secs(8));
        assert_eq!(cache.images.len(), 2, "grows again once shown");
    }

    #[test]
    fn drops_large_images_left_unused() {
        let mut cache = Cache::default();
        let start = Instant::now();
        cache.insert("cover".into(), blank(256), start);
        cache.insert("kept cover".into(), blank(256), start);
        cache.insert("row".into(), blank(48), start);
        let later = start + LARGE_UNUSED_FOR + Duration::from_secs(1);
        cache.used("kept cover", later);
        cache.insert("next".into(), blank(64), later);
        assert!(!cache.images.contains_key("cover"));
        assert!(cache.images.contains_key("kept cover"));
        assert!(cache.images.contains_key("row"), "small images stay");
        assert_eq!(cache.bytes, (256 * 256 + 48 * 48 + 64 * 64) * 4);
    }

    #[test]
    fn large_expiry_follows_the_oldest_surviving_cover() {
        let mut cache = Cache::default();
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        cache.insert("album".into(), blank(256), start);
        cache.insert("artist".into(), blank(256), at(10));
        cache.used("album", at(20));
        let row = blank(64);
        cache.insert("a".into(), row.clone(), at(60));
        assert_eq!(cache.oldest_large, start, "no scan before expiry");
        cache.insert("b".into(), row.clone(), at(61));
        assert_eq!(cache.oldest_large, at(10), "a hit refreshed the album");
        cache.insert("c".into(), row.clone(), at(71));
        assert_eq!(cache.oldest_large, at(20));
        assert!(!cache.images.contains_key("artist"));
        assert!(cache.images.contains_key("album"));
        cache.insert("d".into(), row, at(81));
        assert_eq!(cache.large_count, 0);
        assert_eq!(cache.bytes, 4 * 64 * 64 * 4);
        cache.insert("new".into(), blank(256), at(200));
        assert_eq!(cache.oldest_large, at(200));
    }

    #[test]
    #[ignore = "times the UI cache separately from network, disk and image decoding"]
    fn benchmark_artwork_scroll() {
        let cover = blank(640);
        let row = blank(64);
        let keys: Vec<_> = (0..400)
            .map(|i| format!("64:https://lh3.googleusercontent.com/artwork-{i}"))
            .collect();
        let replay = |legacy: bool| {
            let mut cache = Cache::default();
            let start = Instant::now();
            cache.insert("cover".into(), cover.clone(), start);
            let timer = Instant::now();
            for (i, key) in keys.iter().enumerate() {
                let now = start + Duration::from_millis(i as u64 * 100);
                cache.insert(key.clone(), row.clone(), now);
                if legacy {
                    // Replay the previous per-insert scan on the same fresh set.
                    cache.evict(|e| {
                        e.bytes >= LARGE && now.duration_since(e.used) > LARGE_UNUSED_FOR
                    });
                }
            }
            let elapsed = timer.elapsed();
            assert_eq!(cache.images.len(), 401);
            assert_eq!(cache.bytes, (640 * 640 + 400 * 64 * 64) * 4);
            elapsed
        };
        let mut before = [Duration::ZERO; 9];
        let mut after = before;
        for i in 0..before.len() {
            if i % 2 == 0 {
                before[i] = replay(true);
                after[i] = replay(false);
            } else {
                after[i] = replay(false);
                before[i] = replay(true);
            }
        }
        before.sort_unstable();
        after.sort_unstable();
        eprintln!(
            "400 row inserts with one 640px cover, median of 9: {:?} -> {:?}",
            before[4], after[4]
        );
    }

    #[test]
    fn accounts_for_backdrops_and_trims_idle_cache() {
        let mut cache = Cache::default();
        let start = Instant::now();
        // Six 1 MiB entries stay under 8 MiB, then trim_idle drops LRU excess to 4 MiB.
        for i in 0..6 {
            cache.insert(i.to_string(), blank(512), start + Duration::from_secs(i));
        }
        cache.set_backdrop("5".into(), HEADER, blank(16));
        assert_eq!(cache.bytes, 6 * 1024 * 1024 + 16 * 16 * 4);
        cache.set_backdrop("5".into(), HEADER, blank(8));
        assert_eq!(cache.bytes, 6 * 1024 * 1024 + 8 * 8 * 4);

        cache.trim_idle(start + Duration::from_secs(10));
        assert!(cache.bytes <= IDLE_FLOOR);
        assert!(cache.images.contains_key("5"));

        // Past LARGE_UNUSED_FOR, even small entries clear out and empty maps shrink.
        cache.insert("tiny".into(), blank(48), start + Duration::from_secs(10));
        cache
            .trim_idle(start + Duration::from_secs(10) + LARGE_UNUSED_FOR + Duration::from_secs(1));
        assert!(cache.images.is_empty());
        assert!(cache.backdrops.is_empty());
        assert_eq!(cache.bytes, 0);
        assert_eq!(cache.images.capacity(), 0);
        // Sparse non-empty maps past the 16-slot hysteresis threshold shrink too.
        for i in 0..32 {
            cache.insert(
                format!("s{i}"),
                blank(16),
                start + Duration::from_secs(100 + i),
            );
        }
        let peak_cap = cache.images.capacity();
        assert!(peak_cap > 16);
        cache.evict(|e| e.used < start + Duration::from_secs(131));
        assert_eq!(cache.images.len(), 1);
        cache.shrink_maps();
        assert!(cache.images.capacity() < peak_cap);

        // Adding a backdrop lazily enforces the active cache budget right away.
        let mut bounded = Cache::default();
        for i in 0..8 {
            bounded.insert(i.to_string(), blank(512), start + Duration::from_secs(i));
        }
        fill(&mut bounded, "7", PLAYER);
        assert!(bounded.bytes <= CACHE_BUDGET);
        assert!(bounded.backdrops.contains_key("7"));
    }

    #[test]
    fn snaps_square_edges_to_six_tiers_and_shares_canonical_keys() {
        use crate::api::{CARD_TIER, PLAYER_TIER, SMALL_TIER};

        assert_eq!(SMALL_TIER, 64);
        assert_eq!(CARD_TIER, 192);
        assert_eq!(PLAYER_TIER, 640);
        assert_eq!(CARD, 164);
        assert_eq!(COMPACT_CARD, 120);
        assert_eq!(BANNER, 340);

        let small_url = "https://lh3.googleusercontent.com/abc=w120-h120-l80-rj";
        let card_url = "https://lh3.googleusercontent.com/abc=w544-h544-l90-rj";
        assert_eq!(
            key_for(small_url, ROW, ROW),
            key_for(card_url, PLAYER, PLAYER),
            "different FIFE suffixes collapse to the same 64 tier key"
        );
        assert_eq!(
            key_for(small_url, COMPACT_CARD, COMPACT_CARD),
            key_for(card_url, CARD, CARD),
            "compact and standard 1x cards share the 192 tier key"
        );
        assert_eq!(
            key_for(small_url, CARD, (CARD as f32 * 1.5).round() as u32),
            key_for(card_url, HEADER, HEADER),
            "150% cards and 100% headers share the 256 tier key"
        );
        assert_eq!(
            request_url(small_url, ROW, ROW),
            "https://lh3.googleusercontent.com/abc=w64-h64-l80-rw"
        );
        assert_eq!(
            request_url(small_url, CARD, CARD),
            "https://lh3.googleusercontent.com/abc=w192-h192-l80-rw"
        );
        assert_eq!(
            request_url(small_url, COVER, COVER),
            "https://lh3.googleusercontent.com/abc=w640-h640-l80-rw"
        );
        assert_eq!(
            request_url(small_url, COVER, (COVER as f32 * 1.5).round() as u32),
            "https://lh3.googleusercontent.com/abc=w640-h640-l80-rw",
            "150% DPI cover stays capped at the 640 tier in WebP"
        );
        assert_eq!(
            request_urls(small_url, COVER, COVER).1.as_deref(),
            Some("https://lh3.googleusercontent.com/abc=w640-h640-l80-rj"),
            "JPEG fallback stays wired if WebP ever fails"
        );
    }

    #[test]
    fn reuses_larger_cached_tier_from_memory_and_disk() {
        use std::io::Cursor;

        let url = "https://lh3.googleusercontent.com/tier-reuse=w120-h120-l80-rj";
        let canon = crate::api::canonical_key(url);

        // In-memory reuse: a 640px cover serves smaller tiers locally.
        let mut cache = Cache::default();
        let mut big = SharedPixelBuffer::new(640, 640);
        big.make_mut_slice()
            .fill(slint::Rgba8Pixel::new(220, 40, 40, 255));
        cache.insert(
            square_key(&canon, crate::api::PLAYER_TIER),
            Image::from_rgba8(big),
            Instant::now(),
        );
        let reused = cache
            .larger_cached(&canon, crate::api::SMALL_TIER)
            .expect("finds 640 tier for 64 ask");
        let rgba = reused.to_rgba8().unwrap();
        let (small, accent, backdrop) = downscale(&rgba, crate::api::SMALL_TIER, PLAYER).unwrap();
        assert_eq!((small.width(), small.height()), (64, 64));
        assert!(accent.is_some() && backdrop.is_some());
        assert!(
            cache
                .larger_cached(&canon, crate::api::PLAYER_TIER)
                .is_none(),
            "no tier above 640"
        );

        // Lazy colour derivation when ROW populated the tier before PLAYER.
        let key64 = square_key(&canon, crate::api::SMALL_TIER);
        cache.insert(key64.clone(), Image::from_rgba8(small), Instant::now());
        assert!(!cache.accents.contains_key(&key64));
        assert!(cache.needs_look(&key64, PLAYER) && !cache.needs_look(&key64, ROW));
        let before_bytes = cache.bytes;
        fill(&mut cache, &key64, PLAYER);
        assert!(!cache.needs_look(&key64, PLAYER));
        assert!(cache.accents.contains_key(&key64));
        assert!(
            cache
                .backdrops
                .get(&key64)
                .and_then(|b| b.get(PLAYER))
                .is_some()
        );
        assert!(
            cache.bytes > before_bytes,
            "lazy backdrop bytes are counted"
        );

        // On-disk reuse: 640px file serves a 64px request without touching network.
        let dir = std::env::temp_dir().join(format!("lily-tier-disk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            256,
            256,
            image::Rgb([20, 140, 220]),
        ))
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
        let (url_640, _) = tier_urls(url, crate::api::PLAYER_TIER);
        let (url_64, fb_64) = tier_urls(url, crate::api::SMALL_TIER);
        save(&dir, &url_640, &png.into_inner());
        let bytes = find_disk_variant(
            url,
            &url_64,
            fb_64.as_deref(),
            ROW,
            crate::api::SMALL_TIER,
            |key| read_disk(&dir, key),
        )
        .expect("reads the larger 640 tier bytes from disk");
        let (buf, ..) = decode(&bytes, crate::api::SMALL_TIER, ROW)
            .expect("decodes from the larger 640 tier on disk");
        assert_eq!((buf.width(), buf.height()), (64, 64));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quantises_banners_to_64px_steps_capped_at_2048() {
        assert_eq!(quantise_banner(1), 64);
        assert_eq!(quantise_banner(64), 64);
        assert_eq!(quantise_banner(65), 128);
        assert_eq!(quantise_banner(340), 384);
        assert_eq!(quantise_banner(2048), 2048);
        assert_eq!(quantise_banner(4000), 2048);

        assert_eq!(banner_size(BANNER), (1408, 384));
        assert_eq!(banner_size(BANNER * 2), (2048, 704));

        let url = "https://lh3.googleusercontent.com/artist=w2880-h1200-p-l90-rj";
        assert_eq!(
            request_url(url, BANNER, BANNER),
            "https://lh3.googleusercontent.com/artist=w1408-h384-p-l80-rw"
        );
        assert_eq!(
            request_url(url, BANNER, BANNER * 2),
            "https://lh3.googleusercontent.com/artist=w2048-h704-p-l80-rw"
        );
        assert_eq!(
            request_urls(url, BANNER, BANNER).1.as_deref(),
            Some("https://lh3.googleusercontent.com/artist=w1408-h384-p-l80-rj")
        );
    }

    #[test]
    fn prefetch_skips_ram_disk_and_disallowed_hosts_with_bounded_lane() {
        use crate::api::{CARD_TIER, PLAYER_TIER, SMALL_TIER};

        assert_eq!(PREFETCH_SLOTS, 4);
        assert_eq!(DECODE_SLOTS, 4);
        const { assert!(PREFETCH_SLOTS < PARALLEL_FETCHES) };

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // Disallowed host skips immediately without spawning.
        assert!(prefetch(rt.handle(), "https://example.com/art.jpg", CARD).is_none());

        // RAM hit (exact or larger tier) skips immediately without spawning.
        let url = "https://lh3.googleusercontent.com/prefetch-ram=w120-h120-l80-rj";
        let canon = crate::api::canonical_key(url);
        CACHE.with(|c| {
            c.borrow_mut()
                .insert(square_key(&canon, PLAYER_TIER), blank(16), Instant::now());
        });
        assert!(prefetch(rt.handle(), url, COVER).is_none());
        assert!(prefetch(rt.handle(), url, CARD).is_none());
        assert!(prefetch(rt.handle(), url, ROW).is_none());
        CACHE.with(|c| c.borrow_mut().remove(&square_key(&canon, PLAYER_TIER)));

        // At 300% DPI, logical CARD snaps to PLAYER_TIER just like `load()`.
        set_scale(3.0);
        let hi_url = "https://lh3.googleusercontent.com/prefetch-dpi=w120-h120-l80-rj";
        let hi_canon = crate::api::canonical_key(hi_url);
        assert_eq!(crate::api::snap_artwork_tier(physical(CARD)), PLAYER_TIER);
        CACHE.with(|c| {
            c.borrow_mut().insert(
                square_key(&hi_canon, PLAYER_TIER),
                blank(16),
                Instant::now(),
            );
        });
        assert!(prefetch(rt.handle(), hi_url, CARD).is_none());
        CACHE.with(|c| c.borrow_mut().remove(&square_key(&hi_canon, PLAYER_TIER)));
        set_scale(1.0);

        // Disk hit on exact or larger tier satisfies `disk_has_tier`.
        let dir = std::env::temp_dir().join(format!("lily-prefetch-disk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let disk_url = "https://lh3.googleusercontent.com/prefetch-disk=w120-h120-l80-rj";
        let (url_small, fb_small) = tier_urls(disk_url, SMALL_TIER);
        let (url_card, fb_card) = tier_urls(disk_url, CARD_TIER);
        let (url_player, fb_player) = tier_urls(disk_url, PLAYER_TIER);
        assert!(!disk_has_tier(
            &dir,
            disk_url,
            &url_card,
            fb_card.as_deref(),
            CARD,
            CARD_TIER
        ));
        // Legacy JPEG on disk still satisfies WebP tier lookups cleanly.
        save(&dir, fb_card.as_deref().unwrap(), &[1, 2, 3]);
        assert!(disk_has_tier(
            &dir,
            disk_url,
            &url_card,
            fb_card.as_deref(),
            CARD,
            CARD_TIER
        ));
        assert!(disk_has_tier(
            &dir,
            disk_url,
            &url_small,
            fb_small.as_deref(),
            ROW,
            SMALL_TIER
        ));
        assert!(!disk_has_tier(
            &dir,
            disk_url,
            &url_player,
            fb_player.as_deref(),
            PLAYER,
            PLAYER_TIER
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cached_bytes_reads_largest_disk_tier_without_decoding() {
        use crate::api::{CARD_TIER, PLAYER_TIER, SMALL_TIER};

        let dir = std::env::temp_dir().join(format!("lily-cached-bytes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let url = "https://lh3.googleusercontent.com/smtc-art=w120-h120-l80-rj";
        let cached_bytes_in = |url| cached_file_in(&dir, url).map(|f| std::fs::read(f).unwrap());
        assert_eq!(cached_bytes_in(""), None);
        assert_eq!(cached_bytes_in(url), None);

        save(&dir, &crate::api::resize_thumb(url, SMALL_TIER), b"small");
        assert_eq!(cached_bytes_in(url).as_deref(), Some(b"small".as_slice()));

        save(&dir, &crate::api::resize_thumb(url, CARD_TIER), b"card");
        assert_eq!(cached_bytes_in(url).as_deref(), Some(b"card".as_slice()));

        save(&dir, &crate::api::resize_thumb(url, PLAYER_TIER), b"cover");
        assert_eq!(cached_bytes_in(url).as_deref(), Some(b"cover".as_slice()));

        let ytimg = "https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg";
        save(&dir, ytimg, b"ytimg");
        assert_eq!(cached_bytes_in(ytimg).as_deref(), Some(b"ytimg".as_slice()));
        save(&dir, "https://i.ytimg.com/empty.jpg", b"");
        assert_eq!(cached_bytes_in("https://i.ytimg.com/empty.jpg"), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn evict_drops_all_cached_square_tiers_for_url() {
        use crate::api::{CARD_TIER, SMALL_TIER};

        let target = "https://yt3.ggpht.com/evict-me=s88-c-k-no-rj";
        let other = "https://yt3.ggpht.com/keep-me=s88-c-k-no-rj";
        let canon = crate::api::canonical_key(target);
        let other_canon = crate::api::canonical_key(other);
        let now = Instant::now();
        CACHE.with(|c| {
            let mut cache = c.borrow_mut();
            cache.insert(square_key(&canon, SMALL_TIER), blank(32), now);
            cache.insert(square_key(&canon, CARD_TIER), blank(64), now);
            cache.insert(square_key(&other_canon, SMALL_TIER), blank(32), now);
        });
        assert!(cached(target, AVATAR).is_some());
        assert!(cached(other, AVATAR).is_some());

        evict("");
        evict(target);
        assert!(cached(target, AVATAR).is_none());
        assert!(cached(target, CARD).is_none());
        assert!(cached(other, AVATAR).is_some());

        evict(other);
        assert!(cached(other, AVATAR).is_none());
    }

    #[test]
    fn adjacent_tier_reuse_keeps_placeholders_to_their_own_tier() {
        use crate::api::SMALL_TIER;

        set_scale(1.0);
        let url = "https://lh3.googleusercontent.com/adjacent=w120-h120-l80-rj";
        let canon = crate::api::canonical_key(url);
        let now = Instant::now();

        // 96 serves 64 directly, but a placeholder stays empty so its row still loads 64.
        CACHE.with(|c| {
            let mut cache = c.borrow_mut();
            cache.insert(square_key(&canon, 96), blank(96), now);
        });
        assert_eq!(cached(url, ROW).unwrap().size().width, 96);
        assert_eq!(cached_or_empty(Some(url), ROW).size().width, 0);

        CACHE.with(|c| {
            let mut cache = c.borrow_mut();
            cache.insert(square_key(&canon, SMALL_TIER), blank(64), now);
        });
        assert_eq!(cached_or_empty(Some(url), ROW).size().width, 64);
        assert_eq!(cached_or_empty(Some(url), CARD).size().width, 0);
        evict(url);
        assert!(cached(url, ROW).is_none());
    }

    #[test]
    fn large_banners_do_not_wipe_out_small_thumbnails() {
        let mut cache = Cache::default();
        let start = Instant::now();
        // 100 small 64x64 thumbnails (~1.6 MiB total).
        for i in 0..100 {
            cache.insert(
                format!("thumb-{i}"),
                blank(64),
                start + Duration::from_secs(i),
            );
        }
        assert_eq!(cache.large_count, 0);
        assert_eq!(cache.large_bytes, 0);

        // Insert three 3 MiB banners (9 MiB > 8 MiB budget) after the thumbnails.
        let banner_img = || Image::from_rgba8_premultiplied(SharedPixelBuffer::new(1536, 512));
        for b in 0..3 {
            cache.insert(
                format!("banner-{b}"),
                banner_img(),
                start + Duration::from_secs(200 + b),
            );
        }
        // Old banners shed first; all 100 small thumbnails survive.
        let surviving_thumbs = (0..100)
            .filter(|i| cache.images.contains_key(&format!("thumb-{i}")))
            .count();
        assert_eq!(surviving_thumbs, 100);
        assert!(cache.images.contains_key("banner-2"));
        assert!(!cache.images.contains_key("banner-0"));
        assert!(cache.bytes <= CACHE_BUDGET);
    }

    #[test]
    fn cross_tier_in_flight_coalesces_and_hands_off_bytes_in_ram() {
        let key = "https://lh3.googleusercontent.com/coalesce-test";
        let Claim::Owned(guard) = claim_in_flight(key, 640) else {
            panic!("first claim should own the slot");
        };
        let Claim::Wait(rx) = claim_in_flight(key, 64) else {
            panic!("smaller tier should wait on larger in-flight tier");
        };
        let payload = Arc::new(Downloaded {
            url: key.to_owned(),
            bytes: vec![1, 2, 3, 4],
        });
        guard.finish(Arc::clone(&payload));
        assert!(Arc::ptr_eq(rx.borrow().as_ref().unwrap(), &payload));
        drop(guard);
        assert!(
            !in_flight()
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains_key(key)
        );
    }

    #[tokio::test]
    async fn larger_hits_cooldowns_and_cancellations_leave_the_row_download_attached() {
        let key = "https://lh3.googleusercontent.com/row-still-downloading";
        let primary = format!("{key}=w640-h640-l80-rw");
        let Claim::Owned(row) = claim_in_flight(key, 64) else {
            panic!()
        };
        for hit in [true, false] {
            if !hit {
                record_failed(&primary, DownloadError::Transient);
            }
            let result = shared_artwork(
                (key, 640),
                &primary,
                None,
                640,
                COVER,
                || {
                    assert!(subscribe_in_flight(key, 640).is_none());
                    std::future::ready(hit.then(|| (Pixels::new(1, 1), None, None)))
                },
                |_| std::future::ready(Err(DownloadError::Transient)),
            )
            .await;
            assert_eq!(result.is_some(), hit);
            assert!(subscribe_in_flight(key, 64).is_some());
            assert!(subscribe_in_flight(key, 640).is_none());
        }
        clear_failed_for(key);
        let Claim::Owned(cover) = claim_in_flight(key, 640) else {
            panic!()
        };
        drop(cover);
        let waiting = subscribe_in_flight(key, 64).unwrap();
        row.finish(Arc::new(Downloaded {
            url: key.into(),
            bytes: vec![1],
        }));
        assert!(waiting.borrow().is_some());
    }

    #[tokio::test]
    async fn rechecks_a_miss_when_the_entire_download_raced_the_disk_read() {
        let key = "https://lh3.googleusercontent.com/racing-write";
        let reads = Cell::new(0);
        let disk = || async {
            reads.set(reads.get() + 1);
            if reads.get() == 1 {
                let Claim::Owned(owner) = claim_in_flight(key, 192) else {
                    panic!()
                };
                let image = Arc::new(Downloaded {
                    url: key.into(),
                    bytes: vec![1],
                });
                owner.publish_and_save(image, |_| {}).await;
                None
            } else {
                Some((Pixels::new(1, 1), None, None))
            }
        };
        let result = shared_artwork((key, 192), key, None, 192, CARD, disk, |_| {
            std::future::ready(Err(DownloadError::Transient))
        })
        .await;
        assert!(result.is_some());
        assert_eq!(reads.get(), 2);
    }

    #[tokio::test]
    async fn video_cover_reuses_card_download_that_finished_during_a_disk_miss() {
        let url = "https://i.ytimg.com/vi/shared-card/hqdefault.jpg";
        let flight = |edge| flight_key_and_tier(url, &cache_canonical_key(url), edge, edge);
        let (key, tier) = flight(CARD);
        let Claim::Owned(guard) = claim_in_flight(&key, tier) else {
            panic!()
        };
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(16, 16)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let (primary, fallback) = request_urls(url, COVER, COVER);
        assert_eq!(primary, request_url(url, CARD, CARD));
        let image = Arc::new(Downloaded {
            url: primary.clone(),
            bytes: png.into_inner(),
        });
        let mut writer = Some(guard);
        let miss = || {
            writer.take().unwrap().finish(image.clone());
            std::future::ready(None)
        };
        let (cover_key, cover_tier) = flight(COVER);
        let (pixels, ..) = shared_artwork(
            (&cover_key, cover_tier),
            &primary,
            fallback.as_deref(),
            TOP_TIER,
            COVER,
            miss,
            |_| std::future::ready(Err(DownloadError::Transient)),
        )
        .await
        .expect("no second transfer even after the card's writer has gone");
        assert_eq!((pixels.width(), pixels.height()), (16, 16));
        assert_eq!(flight(ROW), flight(TOP));
        assert!(flight(ROW).1 < cover_tier, "mqdefault cannot serve covers");
        let fife = "https://lh3.googleusercontent.com/sized=w120-h120-l80-rj";
        let sized = |edge| flight_key_and_tier(fife, &cache_canonical_key(fife), edge, edge);
        assert!(
            sized(CARD).1 < sized(COVER).1,
            "FIFE is resized on the wire"
        );
    }

    #[tokio::test]
    async fn cancelled_prefetch_keeps_claim_until_blocking_write_finishes() {
        let key = "https://lh3.googleusercontent.com/blocked-write";
        let Claim::Owned(guard) = claim_in_flight(key, 192) else {
            panic!()
        };
        let Claim::Wait(mut rx) = claim_in_flight(key, 64) else {
            panic!()
        };
        let (started, writing) = oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let image = Arc::new(Downloaded {
            url: key.into(),
            bytes: vec![1],
        });
        let prefetch = tokio::spawn(guard.publish_and_save(image, move |_| {
            started.send(()).unwrap();
            blocked.recv_timeout(Duration::from_secs(5)).unwrap();
        }));
        writing.await.unwrap();
        assert!(rx.borrow_and_update().is_some());
        prefetch.abort();
        assert!(prefetch.await.unwrap_err().is_cancelled());
        assert!(!rx.has_changed().unwrap());
        assert!(matches!(claim_in_flight(key, 192), Claim::Wait(_)));

        release.send(()).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(5), rx.changed())
                .await
                .unwrap()
                .is_err()
        );
        assert!(matches!(claim_in_flight(key, 192), Claim::Owned(_)));
    }

    #[tokio::test]
    async fn visible_art_reclaims_after_two_cancelled_prefetches() {
        let key = "https://lh3.googleusercontent.com/cancel-twice";
        let Claim::Owned(first) = claim_in_flight(key, 192) else {
            panic!()
        };
        let calls = Cell::new(0);
        let request = shared_artwork(
            (key, 64),
            key,
            None,
            64,
            ROW,
            || std::future::ready(None),
            |_| {
                calls.set(calls.get() + 1);
                std::future::ready(Err(DownloadError::Transient))
            },
        );
        tokio::pin!(request);
        // Another prefetch takes the slot before the original waiter can reclaim it.
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(request.as_mut().poll(&mut cx).is_pending());
        drop(first);
        let Claim::Owned(second) = claim_in_flight(key, 192) else {
            panic!()
        };
        assert!(request.as_mut().poll(&mut cx).is_pending());
        drop(second);
        assert!(request.await.is_none());
        assert_eq!(calls.get(), 1);
        clear_failed_for(key);
    }

    #[tokio::test]
    async fn broken_prefetch_pixels_request_only_the_jpeg() {
        let key = "https://lh3.googleusercontent.com/bad-prefetch";
        let primary = "https://lh3.googleusercontent.com/bad-prefetch=w192-h192-l80-rw";
        let jpeg = "https://lh3.googleusercontent.com/bad-prefetch=w192-h192-l80-rj";
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(4, 4)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let mut bytes = png.into_inner();
        let data = bytes.windows(4).position(|w| w == b"IDAT").unwrap() + 4;
        bytes[data] ^= 0xff;
        assert_eq!(valid_image_dimensions(&bytes), Some((4, 4)));
        assert!(decode(&bytes, 192, CARD).is_none());
        let Claim::Owned(guard) = claim_in_flight(key, 192) else {
            panic!()
        };
        guard.finish(Arc::new(Downloaded {
            url: primary.into(),
            bytes,
        }));
        let calls = Cell::new(0);
        let request = shared_artwork(
            (key, 192),
            primary,
            Some(jpeg),
            192,
            CARD,
            || std::future::ready(None),
            |url| {
                assert_eq!(url, jpeg);
                calls.set(calls.get() + 1);
                std::future::ready(Err(DownloadError::Transient))
            },
        );
        let (result, ()) = tokio::join!(biased; request, async { drop(guard) });
        assert!(result.is_none());
        assert_eq!(calls.get(), 1);
        assert!(matches!(
            blocking_failure(primary, Some(jpeg)),
            Some((_, DownloadError::Transient))
        ));
        clear_failed_for(key);
    }

    #[tokio::test]
    async fn broken_prefetch_does_not_shadow_a_cached_jpeg() {
        let dir = std::env::temp_dir().join(format!("lily-broken-art-{}", std::process::id()));
        let url = "https://lh3.googleusercontent.com/broken-disk=w192-h192-l80-rj";
        let (webp, jpeg) = tier_urls(url, 192);
        let mut buffer = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(8, 8)
            .write_to(&mut buffer, image::ImageFormat::Jpeg)
            .unwrap();
        save(&dir, &webp, b"broken");
        save(&dir, jpeg.as_deref().unwrap(), buffer.get_ref());
        let (pixels, ..) =
            read_disk_tier_bounded(dir.clone(), url.into(), webp.clone(), jpeg, CARD, 192)
                .await
                .expect("the first lookup should decode the cached JPEG offline");
        assert_eq!((pixels.width(), pixels.height()), (8, 8));
        assert!(read_disk(&dir, &webp).is_none());
        save(&dir, &webp, b"replacement");
        disk::discard_broken(&dir, disk::disk_hash(&webp), b"broken");
        assert_eq!(
            read_disk(&dir, &webp).as_deref(),
            Some(b"replacement".as_slice())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stationary_shelf_retries_transient_failure_and_rechecks_visibility() {
        let url = "https://lh3.googleusercontent.com/lazy-retry=w192-h192-l80-rj";
        let primary = request_url(url, CARD, physical(CARD));
        let key = key_for(url, CARD, physical(CARD));
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_time()
            .build()
            .unwrap();
        for visible in [false, true] {
            // Join an existing request to exercise the failure without any network I/O.
            PENDING.with_borrow_mut(|p| p.insert(key.clone(), Vec::new()));
            let showing = Cell::new(true);
            let (cancel, cancelled) = oneshot::channel();
            let mut request = std::pin::pin!(load_lazy(
                rt.handle(),
                url,
                CARD,
                || showing.get(),
                || {
                    showing.set(visible);
                    CACHE.with_borrow_mut(|c| c.insert(key.clone(), blank(4), Instant::now()));
                    Some(cancelled)
                }
            ));
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(request.as_mut().poll(&mut cx).is_pending());
            let waiters = PENDING.with_borrow_mut(|p| p.remove(&key).unwrap());
            waiters.into_iter().next().unwrap().send(None).unwrap();
            let until = Instant::now() + Duration::from_millis(20);
            failed_cache()
                .lock()
                .unwrap()
                .insert(primary.clone(), (until, DownloadError::Transient));
            // Construct and poll the delay outside Tokio, as Slint does.
            assert!(Handle::try_current().is_err());
            assert!(request.as_mut().poll(&mut cx).is_pending());
            let result = rt.block_on(request);
            assert_eq!(result.is_some(), visible);
            assert!(Instant::now() >= until);
            drop(cancel);
            evict(url);
        }
    }

    #[test]
    fn rewrites_unsigned_ytimg_to_right_sized_webp_and_strips_rotating_rs_from_keys() {
        let hq = "https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg";
        let (row_url, row_fb) = request_urls(hq, ROW, ROW);
        assert_eq!(
            row_url, "https://i.ytimg.com/vi_webp/dQw4w9WgXcQ/mqdefault.webp",
            "small tiers downgrade hqdefault to clean 16:9 mqdefault WebP"
        );
        assert_eq!(row_fb.as_deref(), Some(hq));

        let (card_url, card_fb) = request_urls(hq, CARD, CARD);
        assert_eq!(
            card_url, "https://i.ytimg.com/vi_webp/dQw4w9WgXcQ/hqdefault.webp",
            "card and header tiers keep full resolution so 180 px mqdefault is never upscaled"
        );
        assert_eq!(card_fb.as_deref(), Some(hq));

        let (cover_url, cover_fb) = request_urls(hq, COVER, COVER);
        assert_eq!(
            cover_url, "https://i.ytimg.com/vi_webp/dQw4w9WgXcQ/hqdefault.webp",
            "large tiers keep full resolution in WebP"
        );
        assert_eq!(cover_fb.as_deref(), Some(hq));

        // Signed `?sqp=...&rs=...` URLs go untouched on the wire, but drop rotating `rs=` in cache keys.
        let signed_a = "https://i.ytimg.com/vi/dQw4w9WgXcQ/sddefault.jpg?sqp=-oaymwEW&rs=AAA111";
        let signed_b = "https://i.ytimg.com/vi/dQw4w9WgXcQ/sddefault.jpg?sqp=-oaymwEW&rs=BBB222";
        assert_eq!(
            request_urls(signed_a, ROW, ROW),
            (signed_a.to_owned(), None)
        );
        assert_eq!(
            &*cache_canonical_key(signed_a),
            "https://i.ytimg.com/vi/dQw4w9WgXcQ/sddefault.jpg?sqp=-oaymwEW"
        );
        assert_eq!(cache_canonical_key(signed_a), cache_canonical_key(signed_b));
        assert_eq!(disk_cache_key(signed_a), disk_cache_key(signed_b));
        assert_eq!(key_for(signed_a, ROW, ROW), key_for(signed_b, ROW, ROW));

        // A cached full-res `i.ytimg.com` WebP satisfies a smaller row tier without a second fetch.
        let dir = std::env::temp_dir().join(format!("lily-ytimg-reuse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        save(&dir, &cover_url, b"hq-webp");
        assert!(disk_has_tier(
            &dir,
            hq,
            &row_url,
            row_fb.as_deref(),
            ROW,
            crate::api::SMALL_TIER
        ));
        assert_eq!(
            find_disk_variant(
                hq,
                &row_url,
                row_fb.as_deref(),
                ROW,
                crate::api::SMALL_TIER,
                |key| read_disk(&dir, key),
            )
            .as_deref(),
            Some(b"hq-webp".as_slice())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_cached_reuses_640px_webp_for_544px_download_covers_as_jpeg() {
        use std::io::Cursor;

        let dir = std::env::temp_dir().join(format!("lily-read-cached-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            32,
            32,
            image::Rgb([40, 120, 220]),
        ));
        let mut webp = Cursor::new(Vec::new());
        img.write_to(&mut webp, image::ImageFormat::WebP).unwrap();
        let webp = webp.into_inner();

        let cover_640_webp = "https://lh3.googleusercontent.com/dl-reuse=w640-h640-l80-rw";
        save(&dir, cover_640_webp, &webp);

        // `downloads.rs` asks for `track.large_thumb()` (544 px JPEG), which previously always missed.
        let download_544 = "https://lh3.googleusercontent.com/dl-reuse=w544-h544-l80-rj";
        let bytes = read_cached_in(&dir, download_544).expect("reuses cached 640 px WebP");
        assert!(
            bytes.starts_with(&[0xFF, 0xD8, 0xFF]),
            "transcoded to JPEG for Windows"
        );
        assert_eq!(valid_image_dimensions(&bytes), Some((32, 32)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn jpeg_fallback_fires_only_for_format_or_missing_errors() {
        use reqwest::StatusCode;

        for status in [
            StatusCode::BAD_REQUEST,
            StatusCode::NOT_FOUND,
            StatusCode::NOT_ACCEPTABLE,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
        ] {
            assert_eq!(classify_http_error(status), DownloadError::Fallback);
        }
        for status in [
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::GONE,
        ] {
            assert_eq!(classify_http_error(status), DownloadError::Permanent);
        }
        for status in [
            StatusCode::REQUEST_TIMEOUT,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::BAD_GATEWAY,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            assert_eq!(classify_http_error(status), DownloadError::Transient);
        }

        let webp = "https://lh3.googleusercontent.com/fallback-policy=w64-h64-l80-rw";
        let jpeg = "https://lh3.googleusercontent.com/fallback-policy=w64-h64-l80-rj";
        let canon = cache_canonical_key(webp);

        clear_failed_for(&canon);
        assert!(!skip_failed(webp, Some(jpeg)));

        // Transient or non-format errors suppress JPEG fallback so timeouts don't double-fetch.
        record_failed(webp, DownloadError::Transient);
        assert!(skip_failed(webp, Some(jpeg)));
        record_failed(webp, DownloadError::Permanent);
        assert!(skip_failed(webp, Some(jpeg)));

        // Format/missing errors allow falling back to JPEG until JPEG also fails.
        record_failed(webp, DownloadError::Fallback);
        assert!(!skip_failed(webp, Some(jpeg)));
        record_failed(jpeg, DownloadError::Transient);
        assert!(skip_failed(webp, Some(jpeg)));

        clear_failed_for(&canon);
    }

    #[test]
    fn fetch_or_join_bytes_joins_in_flight_transcodes_and_evict_clears_disk() {
        use std::io::Cursor;

        assert_eq!(PREFETCH_TIMEOUT, Duration::from_secs(3));
        assert_eq!(TIER_KEYS_CAP, 128);

        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            16,
            16,
            image::Rgb([20, 120, 200]),
        ));
        let mut webp = Cursor::new(Vec::new());
        img.write_to(&mut webp, image::ImageFormat::WebP).unwrap();
        let webp = webp.into_inner();

        let url = "https://lh3.googleusercontent.com/join-download=w544-h544-l80-rj";
        let canon = cache_canonical_key(url);
        let (flight_key, flight_tier) = flight_key_and_tier(url, &canon, COVER, TOP_TIER);
        let Claim::Owned(guard) = claim_in_flight(&flight_key, flight_tier) else {
            panic!("claim should own in-flight slot");
        };
        guard.finish(Arc::new(Downloaded {
            url: url.to_owned(),
            bytes: webp.clone(),
        }));
        let joined = fetch_or_join_bytes(url).expect("joins active in-flight transfer");
        assert!(joined.starts_with(&[0xFF, 0xD8, 0xFF]));
        assert_eq!(valid_image_dimensions(&joined), Some((16, 16)));
        drop(guard);

        let dir = std::env::temp_dir().join(format!("lily-evict-disk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (top_webp, _) = tier_urls(url, TOP_TIER);
        save(&dir, &top_webp, &webp);
        assert!(read_disk(&dir, &top_webp).is_some());
        evict_disk_entry_in(&dir, url);
        assert!(read_disk(&dir, &top_webp).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
