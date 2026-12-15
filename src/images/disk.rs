//! Downloaded artwork kept on disk as it was sent, read before the network,
//! so the next launch shows it without downloading.

use std::{
    collections::{HashMap, VecDeque, hash_map::Entry},
    io,
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use sha1::{Digest, Sha1};

/// Downloaded artwork kept between runs, as it was sent.
const DISK_BUDGET: u64 = 128 * 1024 * 1024;
/// Artwork can change under the same URL, so prunes drop any older than this.
const DISK_MAX_AGE: Duration = Duration::from_secs(90 * 24 * 60 * 60);
/// Pruned again after this much is written, as the app can run for days.
const PRUNE_EVERY: u64 = DISK_BUDGET / 8;
/// Lazily refresh on-disk mtime on read hits only when older than a day.
const TOUCH_STALE_SECS: u64 = 24 * 60 * 60;

#[derive(Default)]
struct DiskIndex {
    ready: bool,
    dir_created: bool,
    /// SHA-1 digest bytes -> `(file_len, last_used_secs)`.
    entries: HashMap<[u8; 20], (u64, u64)>,
    total_bytes: u64,
}

fn index() -> &'static Mutex<DiskIndex> {
    static INDEX: OnceLock<Mutex<DiskIndex>> = OnceLock::new();
    INDEX.get_or_init(Default::default)
}

static PRUNING: AtomicBool = AtomicBool::new(false);
// Counts index resets, so a scan that began before one doesn't seed the files it deleted.
static FORGOTTEN: AtomicU64 = AtomicU64::new(0);

struct PruningGuard;

impl Drop for PruningGuard {
    fn drop(&mut self) {
        PRUNING.store(false, Ordering::Release);
    }
}

fn try_begin_prune() -> Option<PruningGuard> {
    PRUNING
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .ok()
        .map(|_| PruningGuard)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub fn disk_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| crate::settings::data_dir().join("artwork"))
}

pub(super) fn disk_hash(url: &str) -> [u8; 20] {
    Sha1::digest(url.as_bytes()).into()
}

fn hash_to_name(hash: &[u8; 20]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(40);
    for &b in hash {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn parse_hash_name(name: &str) -> Option<[u8; 20]> {
    let bytes = name.as_bytes();
    if bytes.len() != 40 {
        return None;
    }
    let hex = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    };
    let mut out = [0u8; 20];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = (hex(bytes[i * 2])? << 4) | hex(bytes[i * 2 + 1])?;
    }
    Some(out)
}

pub(super) fn disk_name(url: &str) -> String {
    hash_to_name(&disk_hash(url))
}

/// True when `dir` is the default artwork cache and its in-memory `DiskIndex` is seeded.
pub(super) fn is_index_ready(dir: &Path) -> bool {
    dir == disk_dir() && index().lock().unwrap_or_else(PoisonError::into_inner).ready
}

/// Returns `Some(true)` if `url` is known cached (non-empty) in `DiskIndex`, `Some(false)`
/// if known absent (0 NTFS syscalls), or `None` when `dir` is not indexed yet.
pub(super) fn has_in_index(dir: &Path, url: &str) -> Option<bool> {
    if dir != disk_dir() {
        return None;
    }
    let idx = index().lock().unwrap_or_else(PoisonError::into_inner);
    if !idx.ready {
        return None;
    }
    let hash = disk_hash(url);
    Some(idx.entries.get(&hash).is_some_and(|&(len, _)| len > 0))
}

pub(super) fn read(dir: &Path, url: &str) -> Option<Vec<u8>> {
    read_entry(dir, url).map(|(bytes, _)| bytes)
}

/// Keep the hash of the variant that was actually read for invalidation after decoding.
pub(super) fn read_entry(dir: &Path, url: &str) -> Option<(Vec<u8>, [u8; 20])> {
    let is_default = dir == disk_dir();
    let hash = disk_hash(url);
    if is_default {
        let idx = index().lock().unwrap_or_else(PoisonError::into_inner);
        if idx.ready && !idx.entries.contains_key(&hash) {
            return None;
        }
    }
    let path = dir.join(hash_to_name(&hash));
    // A stale read or miss must not overwrite the index update from a concurrent save.
    let _entry = entry_lock(&hash);
    match std::fs::read(&path) {
        Ok(bytes) => {
            if is_default {
                let now = now_secs();
                let should_touch = {
                    let mut idx = index().lock().unwrap_or_else(PoisonError::into_inner);
                    let len = bytes.len() as u64;
                    match idx.entries.get_mut(&hash) {
                        Some((entry_len, last_used)) => {
                            let prev = *last_used;
                            let old_len = *entry_len;
                            *last_used = now;
                            *entry_len = len;
                            if old_len != len {
                                idx.total_bytes =
                                    idx.total_bytes.saturating_sub(old_len).saturating_add(len);
                            }
                            now.saturating_sub(prev) > TOUCH_STALE_SECS
                        }
                        None => {
                            idx.entries.insert(hash, (len, now));
                            idx.total_bytes = idx.total_bytes.saturating_add(len);
                            false
                        }
                    }
                };
                if should_touch {
                    crate::settings::touch(&path);
                }
            }
            Some((bytes, hash))
        }
        Err(e) => {
            if is_default && e.kind() == io::ErrorKind::NotFound {
                forget_entry(&hash);
            }
            None
        }
    }
}

// Serialise file and index changes for each entry without growing a lock map.
fn entry_lock(hash: &[u8; 20]) -> std::sync::MutexGuard<'static, ()> {
    static LOCKS: [Mutex<()>; 64] = [const { Mutex::new(()) }; 64];
    LOCKS[usize::from(hash[0]) % LOCKS.len()]
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn forget_entry(hash: &[u8; 20]) {
    let mut idx = index().lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((old_len, _)) = idx.entries.remove(hash) {
        idx.total_bytes = idx.total_bytes.saturating_sub(old_len);
    }
}

/// A prefetch checks only the header. Discard broken pixels so they cannot
/// shadow a good JPEG, checking for a replacement before removing the file.
pub(super) fn discard_broken(dir: &Path, hash: [u8; 20], broken: &[u8]) {
    let path = dir.join(hash_to_name(&hash));
    let _entry = entry_lock(&hash);
    if std::fs::read(&path).is_ok_and(|bytes| bytes == broken)
        && std::fs::remove_file(path).is_ok()
        && dir == disk_dir()
    {
        forget_entry(&hash);
    }
}

/// Per-artwork JPEG path for Windows Toast notifications when cached art is WebP.
/// The `_toast_` prefix stays outside `DiskIndex` so it never collides with hashed entries.
pub(super) fn toast_jpeg_path(dir: &Path, key: &str) -> PathBuf {
    dir.join(format!("_toast_{}.jpg", hash_to_name(&disk_hash(key))))
}

/// Writes a per-artwork JPEG copy for Windows Toast notifications and prunes older copies,
/// keeping the last few intact so quick skips never race Windows reading the previous URI.
pub(super) fn save_toast_jpeg(dir: &Path, key: &str, jpeg: &[u8]) -> Option<PathBuf> {
    const KEEP_TOASTS: usize = 3;
    static RECENT: OnceLock<Mutex<VecDeque<PathBuf>>> = OnceLock::new();
    static SWEPT: AtomicBool = AtomicBool::new(false);

    let path = toast_jpeg_path(dir, key);
    if !path.is_file() {
        std::fs::create_dir_all(dir)
            .and_then(|()| crate::settings::write_atomic(&path, jpeg))
            .map_err(|e| log::debug!("could not keep toast artwork copy: {e}"))
            .ok()?;
    }
    if dir == disk_dir() {
        let mut recent = RECENT
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !SWEPT.swap(true, Ordering::AcqRel)
            && let Ok(entries) = std::fs::read_dir(dir)
        {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                if name.starts_with("_toast") && name.ends_with(".jpg") && entry.path() != path {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
        recent.retain(|p| p != &path);
        recent.push_back(path.clone());
        while recent.len() > KEEP_TOASTS {
            if let Some(old) = recent.pop_front() {
                let _ = std::fs::remove_file(old);
            }
        }
    }
    Some(path)
}

pub(super) fn save(dir: &Path, url: &str, bytes: &[u8]) {
    static WRITTEN: AtomicU64 = AtomicU64::new(0);
    let is_default = dir == disk_dir();
    let hash = disk_hash(url);
    let path = dir.join(hash_to_name(&hash));

    let entry = entry_lock(&hash);
    let need_dir = if is_default {
        !index()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .dir_created
    } else {
        true
    };
    let mut saved = if need_dir {
        std::fs::create_dir_all(dir).and_then(|()| {
            if is_default {
                index()
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .dir_created = true;
            }
            crate::settings::write_atomic(&path, bytes)
        })
    } else {
        crate::settings::write_atomic(&path, bytes)
    };
    if is_default
        && saved
            .as_ref()
            .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
    {
        saved =
            std::fs::create_dir_all(dir).and_then(|()| crate::settings::write_atomic(&path, bytes));
    }

    if let Err(e) = saved {
        log::debug!("could not keep artwork: {e}");
        return;
    }
    if is_default {
        let len = bytes.len() as u64;
        let now = now_secs();
        let mut idx = index().lock().unwrap_or_else(PoisonError::into_inner);
        idx.dir_created = true;
        if let Some((old_len, _)) = idx.entries.insert(hash, (len, now)) {
            idx.total_bytes = idx.total_bytes.saturating_sub(old_len);
        }
        idx.total_bytes = idx.total_bytes.saturating_add(len);
    }
    drop(entry);
    if WRITTEN.fetch_add(bytes.len() as u64, Ordering::Relaxed) >= PRUNE_EVERY
        && let Some(_guard) = try_begin_prune()
    {
        WRITTEN.store(0, Ordering::Relaxed);
        prune_locked(dir, DISK_BUDGET, DISK_MAX_AGE);
    }
}

/// Drops the index once the folder is cleared behind it; lookups stat files until a prune reseeds it.
pub fn forget_disk_index() {
    let mut idx = index().lock().unwrap_or_else(PoisonError::into_inner);
    FORGOTTEN.fetch_add(1, Ordering::Relaxed);
    *idx = DiskIndex::default();
}

/// Run once at startup, off the UI thread. Prunes stale artwork and seeds `DiskIndex`.
pub fn prune_disk() {
    let Some(_guard) = try_begin_prune() else {
        return;
    };
    scan_and_prune_default(DISK_BUDGET, DISK_MAX_AGE);
}

fn scan_and_prune_default(budget: u64, max_age: Duration) {
    let forgotten = FORGOTTEN.load(Ordering::Relaxed);
    let dir = disk_dir();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            index().lock().unwrap_or_else(PoisonError::into_inner).ready = true;
            return;
        }
        Err(_) => return,
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        let len = meta.len();
        let hash = entry.file_name().to_str().and_then(parse_hash_name);
        files.push((modified, len, entry.path(), hash));
    }
    files.sort_unstable_by_key(|(modified, ..)| *modified);
    let mut total: u64 = files.iter().map(|(_, len, ..)| *len).sum();
    let cutoff = now_secs().saturating_sub(max_age.as_secs());
    let mut kept = Vec::with_capacity(files.len());
    for (modified, len, path, hash) in files {
        if (modified < cutoff || total > budget) && std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
            continue;
        }
        if let Some(hash) = hash {
            kept.push((hash, len, modified));
        }
    }
    let mut idx = index().lock().unwrap_or_else(PoisonError::into_inner);
    if FORGOTTEN.load(Ordering::Relaxed) != forgotten {
        return;
    }
    idx.dir_created = true;
    for (hash, len, modified) in kept {
        // Keep any fresher write that raced with startup seeding.
        idx.entries.entry(hash).or_insert((len, modified));
    }
    idx.total_bytes = idx.entries.values().map(|&(len, _)| len).sum();
    idx.ready = true;
}

/// Evicts oldest `last_used_secs` directly from `DiskIndex` with zero `read_dir`/`metadata` rescans.
fn prune_indexed(dir: &Path, budget: u64, max_age: Duration) {
    let evict = {
        let mut idx = index().lock().unwrap_or_else(PoisonError::into_inner);
        let cutoff = now_secs().saturating_sub(max_age.as_secs());
        if idx.total_bytes <= budget && !idx.entries.values().any(|&(_, ts)| ts < cutoff) {
            return;
        }
        let mut items: Vec<(u64, [u8; 20], u64)> = idx
            .entries
            .iter()
            .map(|(&h, &(len, ts))| (ts, h, len))
            .collect();
        items.sort_unstable_by_key(|&(ts, ..)| ts);
        let mut total = idx.total_bytes;
        let mut evict = Vec::new();
        for (ts, hash, len) in items {
            if ts >= cutoff && total <= budget {
                break;
            }
            evict.push((hash, len, ts));
            total = total.saturating_sub(len);
        }
        for &(hash, ..) in &evict {
            idx.entries.remove(&hash);
        }
        idx.total_bytes = total;
        evict
    };

    let mut failed = Vec::new();
    for (hash, len, ts) in evict {
        match std::fs::remove_file(dir.join(hash_to_name(&hash))) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => failed.push((hash, len, ts)),
        }
    }
    if !failed.is_empty() {
        let mut idx = index().lock().unwrap_or_else(PoisonError::into_inner);
        for (hash, len, ts) in failed {
            if let Entry::Vacant(slot) = idx.entries.entry(hash) {
                slot.insert((len, ts));
                idx.total_bytes = idx.total_bytes.saturating_add(len);
            }
        }
    }
}

fn prune_locked(dir: &Path, budget: u64, max_age: Duration) {
    if dir == disk_dir() {
        if is_index_ready(dir) {
            prune_indexed(dir, budget, max_age);
        } else {
            scan_and_prune_default(budget, max_age);
        }
        return;
    }
    let remove = |path: &Path| std::fs::remove_file(path).is_ok();
    crate::settings::prune(dir, budget, Some(max_age), remove, |_| true);
}

#[cfg(test)]
fn prune(dir: &Path, budget: u64, max_age: Duration) {
    prune_locked(dir, budget, max_age);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_artwork_on_disk_within_its_bounds() {
        let dir = std::env::temp_dir().join(format!("lily-artwork-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = |url: &str| dir.join(disk_name(url));
        for url in ["a", "b", "c"] {
            save(&dir, url, &[0; 10]);
        }
        assert_eq!(std::fs::read(path("a")).unwrap(), [0; 10]);
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            3,
            "no temporary files left"
        );

        let month_ago = SystemTime::now() - DISK_MAX_AGE - Duration::from_secs(60);
        let set = |url, when| {
            let file = std::fs::File::options()
                .write(true)
                .open(path(url))
                .unwrap();
            file.set_modified(when).unwrap();
        };
        set("a", month_ago);
        set("b", SystemTime::now() - Duration::from_secs(60));
        prune(&dir, u64::MAX, DISK_MAX_AGE);
        assert!(!path("a").exists(), "too old");
        assert!(path("b").exists());
        prune(&dir, 15, DISK_MAX_AGE);
        assert!(!path("b").exists(), "the older of two past the budget");
        assert!(path("c").exists());
        assert_eq!(DISK_BUDGET, 128 * 1024 * 1024);
        assert_eq!(DISK_MAX_AGE, Duration::from_secs(90 * 24 * 60 * 60));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
