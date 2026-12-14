//! Loads artwork off the UI thread and caches decoded images on it.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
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

mod colour;
mod disk;

use colour::{Decoded, Pixels, downscale, look_for_edge};
pub use colour::{accent_from_rgba, frost_from_rgba, frost_scrim, look_from_rgba, readable, vivid};
pub(crate) use colour::{decode, valid_image_dimensions};
pub(crate) use disk::read_cached;
pub use disk::{disk_dir, forget_disk_index, prune_disk};
use disk::{disk_name, has_in_index, is_index_ready, read as read_disk, save};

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
/// Low-concurrency lane so background prefetch never starves on-demand visible art.
const PREFETCH_SLOTS: usize = 4;
/// Global cap on concurrent blocking decode, downscale, and disk-tier tasks.
const DECODE_SLOTS: usize = 4;
/// Bounded negative cache so dead/404 thumbnails aren't re-fetched on every scroll-back.
const FAILED_CAP: usize = 256;
const FAILED_PERMANENT_TTL: Duration = Duration::from_secs(5 * 60);
const FAILED_TRANSIENT_TTL: Duration = Duration::from_secs(30);

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::new(Cache::default());
    /// Images being fetched, with whoever else is waiting for each.
    static PENDING: RefCell<HashMap<String, Vec<oneshot::Sender<Option<Image>>>>> =
        RefCell::new(HashMap::new());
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
    let canon = crate::api::canonical_key(url);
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
        // Evict stale large art on insert so one-off covers don't pin RAM forever,
        // skipping the O(N) scan entirely while only small thumbnails are cached.
        if self.large_count > 0 {
            self.evict(|e| e.bytes >= LARGE && now.duration_since(e.used) > LARGE_UNUSED_FOR);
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
    fn evict(&mut self, stale: impl Fn(&Cached) -> bool) {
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

/// `None` while still downloading, `Some(Some(bytes))` on success, `Some(None)` on failure/abort.
type InFlightPayload = Option<Option<Arc<Vec<u8>>>>;
type InFlightEntry = (u64, u32, watch::Receiver<InFlightPayload>);

fn in_flight() -> &'static Mutex<HashMap<String, InFlightEntry>> {
    static IN_FLIGHT: OnceLock<Mutex<HashMap<String, InFlightEntry>>> = OnceLock::new();
    IN_FLIGHT.get_or_init(Default::default)
}

/// Removes `key` from `in_flight` and wakes waiters even if the download task aborts.
struct InFlightGuard {
    key: String,
    id: u64,
    tx: watch::Sender<InFlightPayload>,
}

impl InFlightGuard {
    fn finish(&self, bytes: Option<Arc<Vec<u8>>>) {
        let _ = self.tx.send(Some(bytes));
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        {
            let mut map = in_flight().lock().unwrap_or_else(PoisonError::into_inner);
            if map.get(&self.key).is_some_and(|(id, _, _)| *id == self.id) {
                map.remove(&self.key);
            }
        }
        let _ = self.tx.send_if_modified(|state| {
            if state.is_none() {
                *state = Some(None);
                true
            } else {
                false
            }
        });
    }
}

enum Claim {
    Owned(InFlightGuard),
    Wait(watch::Receiver<InFlightPayload>),
}

/// Coalesces concurrent downloads for `key`: if an equal or larger tier is already in flight,
/// returns `Claim::Wait` so waiters decode directly from its RAM bytes; otherwise claims or
/// upgrades the slot for `tier`.
fn claim_in_flight(key: &str, tier: u32) -> Claim {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let mut map = in_flight().lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((_, existing_tier, rx)) = map.get(key)
        && *existing_tier >= tier
    {
        return Claim::Wait(rx.clone());
    }
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = watch::channel(None);
    map.insert(key.to_owned(), (id, tier, rx));
    Claim::Owned(InFlightGuard {
        key: key.to_owned(),
        id,
        tx,
    })
}

fn failed_cache() -> &'static Mutex<HashMap<String, Instant>> {
    static FAILED: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    FAILED.get_or_init(Default::default)
}

fn is_failed(req_url: &str) -> bool {
    let now = Instant::now();
    let mut map = failed_cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    match map.get(req_url) {
        Some(&until) if now < until => true,
        Some(_) => {
            map.remove(req_url);
            false
        }
        None => false,
    }
}

fn record_failed(req_url: &str, permanent: bool) {
    let now = Instant::now();
    let ttl = if permanent {
        FAILED_PERMANENT_TTL
    } else {
        FAILED_TRANSIENT_TTL
    };
    let mut map = failed_cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if map.len() >= FAILED_CAP && !map.contains_key(req_url) {
        map.retain(|_, &mut until| now < until);
        if map.len() >= FAILED_CAP
            && let Some(oldest) = map
                .iter()
                .min_by_key(|(_, until)| **until)
                .map(|(k, _)| k.clone())
        {
            map.remove(&oldest);
        }
    }
    map.insert(req_url.to_owned(), now + ttl);
}

fn clear_failed_for(canon: &str) {
    let mut map = failed_cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    map.retain(|req_url, _| crate::api::canonical_key(req_url) != canon);
}

/// Returns a cached image without fetching. `edge` is in logical pixels.
/// None while its look is missing, so callers go through `load`, which works it out off-thread.
pub fn cached(url: &str, edge: u32) -> Option<Image> {
    let pixels = physical(edge);
    let key = key_for(url, edge, pixels);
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
            let canon = crate::api::canonical_key(url);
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

// Reads the largest already-cached cover bytes from disk without network or decoding.
pub fn cached_bytes(url: &str) -> Option<Vec<u8>> {
    std::fs::read(cached_file(url)?)
        .ok()
        .filter(|bytes| !bytes.is_empty())
}

// The largest already-cached cover file on disk, for Windows to read itself.
pub fn cached_file(url: &str) -> Option<PathBuf> {
    if url.is_empty() || crate::local::owns(Path::new(url)) {
        return None;
    }
    if let Some(file) = crate::downloads::cover(url) {
        return Some(file);
    }
    cached_file_in(disk_dir(), url)
}

/// True when `resize_thumb` definitely left a non-FIFE URL untouched (e.g. `i.ytimg.com`).
fn is_non_fife(raw_url: &str, req_url: &str) -> bool {
    req_url == raw_url && !raw_url.ends_with("-l80-rj")
}

fn cached_file_in(dir: &Path, url: &str) -> Option<PathBuf> {
    if url.is_empty() {
        return None;
    }
    // An index hit is still checked, as a clear in Settings can delete files behind it.
    let found = |candidate: &str| {
        if has_in_index(dir, candidate) == Some(false) {
            return None;
        }
        let file = dir.join(disk_name(candidate));
        std::fs::metadata(&file)
            .is_ok_and(|meta| meta.len() > 0)
            .then_some(file)
    };
    let mut last: Option<String> = None;
    for tier in crate::api::ARTWORK_TIERS.into_iter().rev() {
        let req_url = crate::api::resize_thumb(url, tier);
        if last.as_deref() == Some(req_url.as_str()) {
            break;
        }
        if let Some(file) = found(&req_url) {
            return Some(file);
        }
        if is_non_fife(url, &req_url) {
            return None;
        }
        last = Some(req_url);
    }
    if last.as_deref() != Some(url) {
        return found(url);
    }
    None
}

/// A colour from the artwork for backgrounds behind it, once loaded.
pub fn accent(url: &str, edge: u32) -> Option<Color> {
    let pixels = physical(edge);
    let key = key_for(url, edge, pixels);
    CACHE.with(|c| {
        let cache = c.borrow();
        if let Some(&color) = cache.accents.get(&key) {
            return Some(color);
        }
        if edge != BANNER {
            let tier = crate::api::snap_artwork_tier(pixels);
            let canon = crate::api::canonical_key(url);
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
    let key = key_for(url, edge, pixels);
    CACHE.with(|c| {
        let cache = c.borrow();
        if let Some(img) = cache.backdrops.get(&key).and_then(|b| b.get(edge)) {
            return Some(img.clone());
        }
        if edge != BANNER {
            let tier = crate::api::snap_artwork_tier(pixels);
            let canon = crate::api::canonical_key(url);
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

fn key_for(url: &str, edge: u32, pixels: u32) -> String {
    let canon = crate::api::canonical_key(url);
    if edge == BANNER {
        let (w, h) = banner_size(pixels);
        format!("banner:{w}x{h}:{canon}")
    } else {
        square_key(&canon, crate::api::snap_artwork_tier(pixels))
    }
}

fn flight_key_and_tier(url: &str, req_url: &str, edge: u32, pixels: u32) -> (String, u32) {
    let canon = crate::api::canonical_key(url);
    if edge == BANNER {
        let (w, h) = banner_size(pixels);
        (format!("banner:{w}x{h}:{canon}"), h)
    } else if is_non_fife(url, req_url) {
        (canon, u32::MAX)
    } else {
        (canon, crate::api::snap_artwork_tier(pixels))
    }
}

/// Larger canonical square tiers above `tier`, smallest first.
fn larger_tiers(tier: u32) -> impl Iterator<Item = u32> {
    crate::api::ARTWORK_TIERS
        .into_iter()
        .filter(move |&candidate| candidate > tier)
}

/// URL requested from the CDN and disk cache for `url` at `edge` and `pixels`.
fn request_url(url: &str, edge: u32, pixels: u32) -> String {
    if edge == BANNER {
        let (w, h) = banner_size(pixels);
        crate::api::cropped(url, w, h)
    } else {
        crate::api::resize_thumb(url, crate::api::snap_artwork_tier(pixels))
    }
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

/// Fetches `url` at `edge` logical pixels, on the UI thread. Requests for an
/// image already on its way share it; one no longer `wanted` by anyone is
/// skipped when its turn comes, as a page's art is once the page is left.
pub async fn load(
    rt: &Handle,
    url: &str,
    edge: u32,
    wanted: impl FnOnce() -> bool,
) -> Option<Image> {
    let pixels = physical(edge);
    let key = key_for(url, edge, pixels);
    if let Some(image) = cached_key(&key) {
        fill_look(rt, &key, edge, &image).await;
        return Some(image);
    }
    // Adjacent-tier RAM reuse: return a cached tier within 1.5x (96 for 64, 256 for 192,
    // 384 for 256) directly with zero resize and zero extra cache slot.
    if edge != BANNER {
        let tier = crate::api::snap_artwork_tier(pixels);
        let canon = crate::api::canonical_key(url);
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
            let canon = crate::api::canonical_key(url);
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

/// True when `req_url` or any larger canonical square tier already sits on disk.
fn disk_has_tier(dir: &Path, raw_url: &str, req_url: &str, tier: u32) -> bool {
    let present = |candidate: &str| {
        has_in_index(dir, candidate).unwrap_or_else(|| dir.join(disk_name(candidate)).is_file())
    };
    if present(req_url) {
        return true;
    }
    if is_non_fife(raw_url, req_url) {
        return false;
    }
    for larger in larger_tiers(tier) {
        let larger_url = crate::api::resize_thumb(raw_url, larger);
        if larger_url == req_url {
            break;
        }
        if present(&larger_url) {
            return true;
        }
    }
    false
}

fn disk_has_tier_for_edge(
    dir: &Path,
    raw_url: &str,
    req_url: &str,
    edge: u32,
    target: u32,
) -> bool {
    if edge == BANNER {
        return has_in_index(dir, req_url)
            .unwrap_or_else(|| dir.join(disk_name(req_url)).is_file());
    }
    disk_has_tier(dir, raw_url, req_url, target)
}

/// Warms `url` at logical square `edge` into the disk cache using the prefetch lane,
/// returning `None` on a RAM hit, in-flight download, negative-cache hit, or disallowed host.
pub fn prefetch(rt: &Handle, url: &str, edge: u32) -> Option<AbortHandle> {
    let pixels = physical(edge);
    let tier = crate::api::snap_artwork_tier(pixels);
    let canon = crate::api::canonical_key(url);
    let key = square_key(&canon, tier);
    let in_ram = CACHE.with(|c| {
        let cache = c.borrow();
        cache.images.contains_key(&key) || cache.larger_cached(&canon, tier).is_some()
    });
    if in_ram || PENDING.with(|p| p.borrow().contains_key(&key)) {
        return None;
    }
    if crate::downloads::cover(url).is_some() || crate::local::owns(url.as_ref()) {
        return None;
    }
    let req_url = crate::api::resize_thumb(url, tier);
    if !crate::http::allowed(&req_url) || is_failed(&req_url) {
        return None;
    }
    let (flight_key, flight_tier) = flight_key_and_tier(url, &req_url, edge, pixels);
    if in_flight()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&flight_key)
        .is_some_and(|(_, existing_tier, _)| *existing_tier >= flight_tier)
    {
        return None;
    }
    let raw_url = url.to_owned();
    let task = rt.spawn(async move {
        // Acquire the 4-slot prefetch lane before the shared pool so visible art keeps priority.
        let Ok(_prefetch_permit) = Arc::clone(prefetch_permits()).acquire_owned().await else {
            return;
        };
        let on_disk = if is_index_ready(disk_dir()) {
            disk_has_tier(disk_dir(), &raw_url, &req_url, tier)
        } else {
            tokio::task::spawn_blocking({
                let raw_url = raw_url.clone();
                let req_url = req_url.clone();
                move || disk_has_tier(disk_dir(), &raw_url, &req_url, tier)
            })
            .await
            .unwrap_or(false)
        };
        if on_disk {
            return;
        }
        let Ok(_other_permit) = Arc::clone(permits(CARD)).acquire_owned().await else {
            return;
        };
        let Claim::Owned(guard) = claim_in_flight(&flight_key, flight_tier) else {
            return;
        };
        let bytes = match download(&req_url).await {
            Ok(bytes) => Arc::new(bytes),
            Err(permanent) => {
                record_failed(&req_url, permanent);
                return;
            }
        };
        // Header check + disk save run off-thread without taking a decode slot so
        // background prefetch never stalls visible artwork decodes.
        let _ = tokio::task::spawn_blocking(move || {
            if valid_image_dimensions(&bytes).is_some() {
                // Hand bytes directly to any coalesced `fetch()` waiter in RAM before writing disk.
                guard.finish(Some(Arc::clone(&bytes)));
                save(disk_dir(), &req_url, &bytes);
            } else {
                record_failed(&req_url, true);
                guard.finish(None);
            }
        })
        .await;
    });
    Some(task.abort_handle())
}

// Reads raw cached bytes for `req_url` or a larger canonical square tier from `dir`.
fn read_disk_tier_bytes(
    dir: &Path,
    raw_url: &str,
    req_url: &str,
    edge: u32,
    target: u32,
) -> Option<Vec<u8>> {
    if let Some(bytes) = read_disk(dir, req_url) {
        return Some(bytes);
    }
    if edge == BANNER || is_non_fife(raw_url, req_url) {
        return None;
    }
    for larger in larger_tiers(target) {
        let larger_url = crate::api::resize_thumb(raw_url, larger);
        if larger_url == req_url {
            break;
        }
        if let Some(bytes) = read_disk(dir, &larger_url) {
            return Some(bytes);
        }
    }
    None
}

async fn read_disk_tier_bounded(
    url: String,
    req_url: String,
    edge: u32,
    target: u32,
) -> Option<Decoded> {
    // When DiskIndex is ready, skip the blocking-pool hop entirely on cache miss.
    if is_index_ready(disk_dir())
        && !disk_has_tier_for_edge(disk_dir(), &url, &req_url, edge, target)
    {
        return None;
    }
    // Probe disk cache before grabbing a decode slot so misses never stall real decodes.
    let bytes = tokio::task::spawn_blocking(move || {
        read_disk_tier_bytes(disk_dir(), &url, &req_url, edge, target)
    })
    .await
    .ok()??;
    let slot = acquire_decode_slot().await?;
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        decode(&bytes, target, edge)
    })
    .await
    .ok()?
}

/// The artwork at `req_url`, capped so a misbehaving host can't balloon memory.
/// Returns `Err(true)` for permanent client errors (4xx except 408/429) and `Err(false)`
/// for transient network/server errors.
async fn download(req_url: &str) -> Result<Vec<u8>, bool> {
    const LIMIT: usize = 16 << 20;
    let response = crate::http::client()
        .get(req_url)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|_| false)?;
    let status = response.status();
    if !status.is_success() {
        let permanent =
            status.is_client_error() && status.as_u16() != 408 && status.as_u16() != 429;
        return Err(permanent);
    }
    crate::http::body(response, LIMIT).await.map_err(|_| false)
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
    let req_url = request_url(&url, edge, pixels);
    if !crate::http::allowed(&req_url) {
        log::debug!("skipped artwork from a host YouTube does not use");
        return None;
    }
    if is_failed(&req_url) {
        return None;
    }
    let (flight_key, flight_tier) = flight_key_and_tier(&url, &req_url, edge, pixels);
    rt.spawn(async move {
        let _permit = permit;
        if let Some(decoded) =
            read_disk_tier_bounded(url.clone(), req_url.clone(), edge, target).await
        {
            return Some(decoded);
        }
        // Coalesce with any concurrent download of an equal or larger tier (prefetch or load)
        // and decode directly from its shared RAM bytes with zero disk re-read.
        let guard = match claim_in_flight(&flight_key, flight_tier) {
            Claim::Owned(guard) => guard,
            Claim::Wait(mut rx) => {
                let _ = rx.wait_for(Option::is_some).await;
                let bytes = rx.borrow().clone().flatten();
                if let Some(bytes) = bytes {
                    let slot = acquire_decode_slot().await?;
                    return tokio::task::spawn_blocking(move || {
                        let _slot = slot;
                        decode(&bytes, target, edge)
                    })
                    .await
                    .ok()?;
                }
                if let Some(decoded) =
                    read_disk_tier_bounded(url.clone(), req_url.clone(), edge, target).await
                {
                    return Some(decoded);
                }
                if is_failed(&req_url) {
                    return None;
                }
                match claim_in_flight(&flight_key, flight_tier) {
                    Claim::Owned(guard) => guard,
                    Claim::Wait(mut rx2) => {
                        let _ = rx2.wait_for(Option::is_some).await;
                        let bytes = rx2.borrow().clone().flatten()?;
                        let slot = acquire_decode_slot().await?;
                        return tokio::task::spawn_blocking(move || {
                            let _slot = slot;
                            decode(&bytes, target, edge)
                        })
                        .await
                        .ok()?;
                    }
                }
            }
        };
        let bytes = match download(&req_url).await {
            Ok(bytes) => Arc::new(bytes),
            Err(permanent) => {
                record_failed(&req_url, permanent);
                return None;
            }
        };
        let slot = acquire_decode_slot().await?;
        // Release the decode slot right after decoding so disk save and prune never hold it.
        tokio::task::spawn_blocking(move || {
            let decoded = decode(&bytes, target, edge);
            drop(slot);
            let Some(decoded) = decoded else {
                record_failed(&req_url, true);
                guard.finish(None);
                return None;
            };
            // Broadcast verified bytes in RAM to coalesced waiters before writing to disk.
            guard.finish(Some(Arc::clone(&bytes)));
            save(disk_dir(), &req_url, &bytes);
            Some(decoded)
        })
        .await
        .ok()?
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
            request_url(small_url, COVER, COVER),
            "https://lh3.googleusercontent.com/abc=w640-h640-l80-rj"
        );
        assert_eq!(
            request_url(small_url, COVER, (COVER as f32 * 1.5).round() as u32),
            "https://lh3.googleusercontent.com/abc=w640-h640-l80-rj",
            "150% DPI cover stays capped at the 640 tier"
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
        let url_640 = crate::api::resize_thumb(url, crate::api::PLAYER_TIER);
        let url_64 = crate::api::resize_thumb(url, crate::api::SMALL_TIER);
        save(&dir, &url_640, &png.into_inner());
        let bytes = read_disk_tier_bytes(&dir, url, &url_64, ROW, crate::api::SMALL_TIER)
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
            "https://lh3.googleusercontent.com/artist=w1408-h384-p-l80-rj"
        );
        assert_eq!(
            request_url(url, BANNER, BANNER * 2),
            "https://lh3.googleusercontent.com/artist=w2048-h704-p-l80-rj"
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
        let url_small = crate::api::resize_thumb(disk_url, SMALL_TIER);
        let url_card = crate::api::resize_thumb(disk_url, CARD_TIER);
        let url_player = crate::api::resize_thumb(disk_url, PLAYER_TIER);
        assert!(!disk_has_tier(&dir, disk_url, &url_card, CARD_TIER));
        save(&dir, &url_card, &[1, 2, 3]);
        assert!(disk_has_tier(&dir, disk_url, &url_card, CARD_TIER));
        assert!(disk_has_tier(&dir, disk_url, &url_small, SMALL_TIER));
        assert!(!disk_has_tier(&dir, disk_url, &url_player, PLAYER_TIER));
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
        let payload = Arc::new(vec![1u8, 2, 3, 4]);
        guard.finish(Some(Arc::clone(&payload)));
        assert_eq!(rx.borrow().clone().flatten().as_deref(), Some(&*payload));
        drop(guard);
        assert!(
            !in_flight()
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains_key(key)
        );
    }
}
