//! Songs played lately, each stream's file as YouTube served it, in
//! `audio\` beside a sidecar naming it, so they play again without the
//! network; those played longest ago go first past the size Settings sets.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use serde::{Deserialize, Serialize};

use crate::{
    api,
    audio::{self, Keep},
    settings::{self, Quality},
    streams::ResolvedStream,
};

/// What a kept file is, and what it was kept under.
#[derive(Serialize, Deserialize)]
struct Entry {
    /// Its song, as file names ignore case and video IDs don't.
    id: String,
    stream: ResolvedStream,
    quality: Quality,
    /// Kept from the Premium path's answer; one kept without it is asked
    /// for again once that is wanted.
    premium_path: bool,
}

/// Held while pruning, clearing or measuring, so two prunes never count the
/// same files and a size is never read halfway through a clear.
static TIDYING: Mutex<()> = Mutex::new(());

fn tidying() -> MutexGuard<'static, ()> {
    TIDYING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The size Settings sets, read as each prune runs rather than as its
/// download started, so a change mid-song counts at once.
static BUDGET: AtomicU64 = AtomicU64::new(settings::mb_bytes(settings::DEFAULT_AUDIO_CACHE_MB));

pub fn set_budget(bytes: u64) {
    BUDGET.store(bytes, Ordering::Relaxed);
}

pub fn budget() -> u64 {
    BUDGET.load(Ordering::Relaxed)
}

/// Copies that failed to play this run, refused until a copy kept after is
/// kept over them.
struct Failed {
    /// Oldest first, each with its failure's number.
    copies: Vec<(PathBuf, u64)>,
    /// Failures so far, so the failing stream's own keep, should it finish
    /// after, lifts no refusal.
    count: u64,
}

static FAILED: Mutex<Failed> = Mutex::new(Failed {
    copies: Vec::new(),
    count: 0,
});
/// Past this many the oldest refusal goes, costing one more failed try of it.
const FAILED_LIMIT: usize = 16;
/// Skip NTFS mtime updates on cache hits already touched within this window.
const TOUCH_STALE: Duration = Duration::from_secs(60 * 60);

fn failed() -> MutexGuard<'static, Failed> {
    FAILED.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Copy)]
struct CachedMeta {
    size: u64,
    modified: SystemTime,
    quality: Quality,
    premium_path: bool,
    itag: u32,
}

enum CacheIndex {
    /// Buffers `keep()`/`remove()` updates until startup `sweep()` finishes scanning disk.
    Pending {
        added: HashMap<String, CachedMeta>,
        removed: HashSet<String>,
    },
    Ready {
        entries: HashMap<String, CachedMeta>,
        total_bytes: u64,
    },
}

impl CacheIndex {
    fn pending() -> Self {
        Self::Pending {
            added: HashMap::new(),
            removed: HashSet::new(),
        }
    }

    fn may_hold(&self, id: &str) -> bool {
        match self {
            Self::Pending { removed, .. } => !removed.contains(id),
            Self::Ready { entries, .. } => entries.contains_key(id),
        }
    }

    fn insert(&mut self, id: String, meta: CachedMeta) {
        match self {
            Self::Pending { added, removed } => {
                removed.remove(&id);
                added.insert(id, meta);
            }
            Self::Ready {
                entries,
                total_bytes,
            } => {
                if let Some(old) = entries.insert(id, meta) {
                    *total_bytes = total_bytes.saturating_sub(old.size);
                }
                *total_bytes = total_bytes.saturating_add(meta.size);
            }
        }
    }

    fn remove(&mut self, id: &str) {
        match self {
            Self::Pending { added, removed } => {
                added.remove(id);
                removed.insert(id.to_owned());
            }
            Self::Ready {
                entries,
                total_bytes,
            } => {
                if let Some(old) = entries.remove(id) {
                    *total_bytes = total_bytes.saturating_sub(old.size);
                }
            }
        }
    }

    fn touch(&mut self, id: &str, now: SystemTime) {
        match self {
            Self::Pending { added, .. } => {
                if let Some(meta) = added.get_mut(id) {
                    meta.modified = now;
                }
            }
            Self::Ready { entries, .. } => {
                if let Some(meta) = entries.get_mut(id) {
                    meta.modified = now;
                }
            }
        }
    }

    fn finish_sweep(&mut self, mut present: HashMap<String, CachedMeta>) {
        match self {
            Self::Pending { added, removed } => {
                present.retain(|id, _| !removed.contains(id));
                present.extend(added.drain());
                let total_bytes = present.values().map(|m| m.size).sum();
                *self = Self::Ready {
                    entries: present,
                    total_bytes,
                };
            }
            Self::Ready {
                entries,
                total_bytes,
            } => {
                for (id, meta) in present {
                    if let Some(old) = entries.insert(id, meta) {
                        *total_bytes = total_bytes.saturating_sub(old.size);
                    }
                    *total_bytes = total_bytes.saturating_add(meta.size);
                }
            }
        }
    }
}

type IndexSlot = Arc<Mutex<CacheIndex>>;

/// Cached video IDs present in the default audio cache folder, populated by `sweep()`.
fn default_index() -> IndexSlot {
    static INDEX: OnceLock<IndexSlot> = OnceLock::new();
    Arc::clone(INDEX.get_or_init(|| Arc::new(Mutex::new(CacheIndex::pending()))))
}

#[derive(Clone)]
pub struct AudioCache {
    dir: PathBuf,
    /// Whether a song is downloaded to keep, which is then never kept here.
    downloaded: fn(&str) -> bool,
    index: Option<IndexSlot>,
}

/// In the data folder, kept through signing in or out.
impl Default for AudioCache {
    fn default() -> Self {
        Self {
            dir: settings::data_dir().join("audio"),
            downloaded: crate::downloads::holds,
            index: Some(default_index()),
        }
    }
}

// Only ever a `settings` scan filter, which already skips all but plain files.
fn is_song(path: &Path) -> bool {
    path.extension().is_some_and(|x| x == "audio")
}

/// Free accounts get the same Opus stream for High and Normal, so collapse them into one tier.
fn effective_quality(quality: Quality, premium_path: bool) -> Quality {
    if !premium_path && quality == Quality::High {
        Quality::Normal
    } else {
        quality
    }
}

impl AudioCache {
    /// A song's file and sidecar. IDs are checked to be YouTube's before
    /// any path is made of one.
    fn paths(&self, id: &str) -> Option<(PathBuf, PathBuf)> {
        let path = |extension| self.dir.join(format!("{id}.{extension}"));
        api::is_video_id(id).then(|| (path("audio"), path("json")))
    }

    /// `id`'s sidecar and file, should the file be as long as it says and not
    /// have failed to play. One gone or cut short is deleted unless in use.
    fn whole(&self, id: &str) -> Option<(Entry, PathBuf, Option<SystemTime>)> {
        let (audio, sidecar) = self.paths(id)?;
        if failed().copies.iter().any(|(p, _)| *p == audio) {
            return None;
        }
        if !std::fs::symlink_metadata(&sidecar).is_ok_and(|m| m.file_type().is_file()) {
            return None;
        }
        let entry: Entry = settings::read_json(&sidecar)?;
        if entry.id != id {
            return None;
        }
        let size = entry.stream.size;
        match std::fs::symlink_metadata(&audio) {
            Ok(meta) if meta.file_type().is_file() && size > 0 && meta.len() == size => {
                Some((entry, audio, meta.modified().ok()))
            }
            Ok(meta) if !meta.file_type().is_file() => None,
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => None,
            // One in use may be a new copy whose sidecar is still to come.
            _ if audio::in_use(&audio) => None,
            _ => {
                self.remove(id);
                None
            }
        }
    }

    /// Fast non-blocking check so uncached taps skip `spawn_blocking` and disk I/O.
    /// Returns `true` until startup `sweep()` finishes populating the index.
    pub fn may_hold(&self, id: &str) -> bool {
        let Some((audio, _)) = self.paths(id) else {
            return false;
        };
        if failed().copies.iter().any(|(p, _)| *p == audio) {
            return false;
        }
        let Some(index) = &self.index else {
            return true;
        };
        let guard = index.lock().unwrap_or_else(PoisonError::into_inner);
        guard.may_hold(id)
    }

    /// Fast non-blocking list of complete cached video IDs once startup `sweep()` finishes.
    pub fn ready_complete_ids(&self) -> Option<HashSet<String>> {
        let index = self.index.as_ref()?;
        let mut ids: HashSet<String> = {
            let guard = index.lock().unwrap_or_else(PoisonError::into_inner);
            match &*guard {
                CacheIndex::Ready { entries, .. } => entries.keys().cloned().collect(),
                CacheIndex::Pending { .. } => return None,
            }
        };
        let failed = failed();
        if !failed.copies.is_empty() {
            ids.retain(|id| {
                let audio = self.dir.join(format!("{id}.audio"));
                !failed.copies.iter().any(|(p, _)| *p == audio)
            });
        }
        Some(ids)
    }

    /// Whether `id` is a complete, non-failed cached copy; false until `sweep()` finishes.
    pub fn is_ready_complete(&self, id: &str) -> bool {
        let (Some(index), Some((audio, _))) = (&self.index, self.paths(id)) else {
            return false;
        };
        let ready = matches!(
            &*index.lock().unwrap_or_else(PoisonError::into_inner),
            CacheIndex::Ready { entries, .. } if entries.contains_key(id)
        );
        ready && !failed().copies.iter().any(|(p, _)| *p == audio)
    }

    /// Disk scan of complete, non-failed cached video IDs with valid sidecars. Blocking.
    fn scan_complete_ids(&self) -> HashSet<String> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return HashSet::new();
        };
        entries
            .filter_map(|e| {
                let e = e.ok()?;
                if !e.file_type().ok()?.is_file() {
                    return None;
                }
                let path = e.path();
                if path.extension().and_then(|x| x.to_str()) != Some("json") {
                    return None;
                }
                let id = path.file_stem()?.to_str()?;
                self.whole(id).map(|_| id.to_owned())
            })
            .collect()
    }

    /// Complete, non-failed cached video IDs for Downloads; reuses the in-memory index when ready.
    pub fn complete_ids(&self) -> HashSet<String> {
        self.ready_complete_ids()
            .unwrap_or_else(|| self.scan_complete_ids())
    }

    /// `id`'s kept stream, should it be whole and kept at `quality` or better,
    /// through the Premium path should that be wanted. Blocking.
    pub fn find(&self, id: &str, quality: Quality, premium_path: bool) -> Option<ResolvedStream> {
        let wanted = effective_quality(quality, premium_path);
        if let Some(index) = &self.index {
            let guard = index.lock().unwrap_or_else(PoisonError::into_inner);
            if let CacheIndex::Ready { entries, .. } = &*guard {
                let meta = entries.get(id)?;
                if effective_quality(meta.quality, meta.premium_path) < wanted
                    || (premium_path && !meta.premium_path)
                {
                    return None;
                }
            }
        }
        self.find_if(id, |entry| {
            effective_quality(entry.quality, entry.premium_path) >= wanted
                && (!premium_path || entry.premium_path)
        })
    }

    /// `id`'s kept stream at any quality or path, for playing offline. Blocking.
    pub fn find_any(&self, id: &str) -> Option<ResolvedStream> {
        if let Some(index) = &self.index {
            let guard = index.lock().unwrap_or_else(PoisonError::into_inner);
            if let CacheIndex::Ready { entries, .. } = &*guard
                && !entries.contains_key(id)
            {
                return None;
            }
        }
        self.find_if(id, |_| true)
    }

    fn find_if(&self, id: &str, accept: impl FnOnce(&Entry) -> bool) -> Option<ResolvedStream> {
        let (entry, audio, modified) = self.whole(id)?;
        if !accept(&entry) {
            return None;
        }
        let now = SystemTime::now();
        let fresh = modified
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age < TOUCH_STALE);
        if !fresh {
            settings::touch(&audio);
        }
        // Keep in-memory LRU accurate even while disk mtime updates are throttled hourly.
        if let Some(index) = &self.index {
            index
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .touch(id, now);
        }
        let mut stream = entry.stream;
        // Legacy web/Premium sidecars kept `-7 LKFS` loudness even on free itags.
        if entry.premium_path && stream.levelled.is_none() {
            stream.loudness_db = stream.loudness_db.map(|db| db + 7.0);
            stream.levelled = Some(true);
        }
        Some(ResolvedStream {
            file: Some(audio),
            ..stream
        })
    }

    /// `id`'s kept file, should it be `stream`'s very encode, for Downloads to
    /// move rather than fetch again. Blocking.
    pub fn holding(&self, id: &str, stream: &ResolvedStream) -> Option<PathBuf> {
        if let Some(index) = &self.index {
            let guard = index.lock().unwrap_or_else(PoisonError::into_inner);
            if let CacheIndex::Ready { entries, .. } = &*guard {
                let meta = entries.get(id)?;
                if (meta.itag, meta.size) != (stream.itag, stream.size) {
                    return None;
                }
            }
        }
        let (entry, audio, _) = self.whole(id)?;
        ((entry.stream.itag, entry.stream.size) == (stream.itag, stream.size)).then_some(audio)
    }

    /// Refuses `id`'s copy, which failed to play, until another is kept over
    /// it, so it neither plays again nor goes to Downloads. Touches no disk.
    pub fn failed_to_play(&self, id: &str) {
        let Some((audio, _)) = self.paths(id) else {
            return;
        };
        let failed = &mut *failed();
        failed.copies.retain(|(p, _)| *p != audio);
        if failed.copies.len() >= FAILED_LIMIT {
            failed.copies.remove(0);
        }
        failed.copies.push((audio, failed.count));
        failed.count += 1;
    }

    /// Where `id`'s stream is kept once played, unless of no known length,
    /// past the budget or not resolved to play. Touches no disk (UI thread).
    pub fn keep(&self, id: &str, stream: &ResolvedStream) -> Option<Keep> {
        let (raw_quality, premium_path) = stream.asked?;
        let quality = effective_quality(raw_quality, premium_path);
        let (path, sidecar) = self.paths(id)?;
        if stream.size == 0 || stream.size > budget() {
            return None;
        }
        let entry = Entry {
            id: id.to_owned(),
            // Without its first bytes or SABR config, which the closure need not hold.
            stream: ResolvedStream {
                head: Default::default(),
                sabr: None,
                ..stream.clone()
            },
            quality,
            premium_path,
        };
        let (audio, since, cache) = (path.clone(), failed().count, self.clone());
        let kept = move |write: audio::WriteOut| {
            // A better copy kept stays, and a song downloaded needs none.
            let better = (cache.whole(&entry.id)).is_some_and(|(held, _, _)| {
                (
                    effective_quality(held.quality, held.premium_path),
                    held.premium_path,
                ) > (quality, premium_path)
            });
            if better || (cache.downloaded)(&entry.id) {
                return Ok(());
            }
            std::fs::create_dir_all(&cache.dir)?;
            settings::write_atomic_parts(&audio, write)?;
            // Checked again once in place, so a download finishing meanwhile
            // either is seen here or removes it after.
            if (cache.downloaded)(&entry.id)
                || !settings::save_json(&sidecar, &entry, "a song played")
            {
                cache.remove(&entry.id);
            } else {
                (failed().copies).retain(|(p, failure)| *p != audio || *failure >= since);
                if let Some(index) = &cache.index {
                    index.lock().unwrap_or_else(PoisonError::into_inner).insert(
                        entry.id.clone(),
                        CachedMeta {
                            size: entry.stream.size,
                            modified: SystemTime::now(),
                            quality: entry.quality,
                            premium_path: entry.premium_path,
                            itag: entry.stream.itag,
                        },
                    );
                }
            }
            cache.prune();
            Ok(())
        };
        Some(Keep {
            path,
            kept: Box::new(kept),
        })
    }

    /// Deletes the songs played longest ago until the rest fit the budget,
    /// never one playing or queued. Blocking.
    pub fn prune(&self) {
        let target = budget();
        if let Some(index) = &self.index {
            let guard = index.lock().unwrap_or_else(PoisonError::into_inner);
            if let CacheIndex::Ready { total_bytes, .. } = &*guard
                && *total_bytes <= target
            {
                return;
            }
        }
        let _tidying = tidying();
        self.prune_to(target);
    }

    // Drops externally deleted entries from the ready index while keeping in-memory LRU times.
    fn reconcile_index(&self, index: &IndexSlot) {
        let present: HashMap<String, u64> = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries
                .flatten()
                .filter_map(|entry| {
                    if !entry.file_type().ok()?.is_file() {
                        return None;
                    }
                    let path = entry.path();
                    if path.extension().and_then(|x| x.to_str()) != Some("audio") {
                        return None;
                    }
                    let stem = path.file_stem()?.to_str()?;
                    let len = entry.metadata().ok()?.len();
                    Some((stem.to_ascii_lowercase(), len))
                })
                .collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(_) => return,
        };
        let mut guard = index.lock().unwrap_or_else(PoisonError::into_inner);
        if let CacheIndex::Ready {
            entries,
            total_bytes,
        } = &mut *guard
        {
            entries.retain(|id, meta| {
                present
                    .get(&id.to_ascii_lowercase())
                    .is_some_and(|&len| len == meta.size)
            });
            *total_bytes = entries.values().map(|m| m.size).sum();
        }
    }

    fn prune_to(&self, budget: u64) {
        if let Some(index) = &self.index {
            let needs_reconcile = {
                let guard = index.lock().unwrap_or_else(PoisonError::into_inner);
                match &*guard {
                    CacheIndex::Ready { total_bytes, .. } => {
                        if *total_bytes <= budget {
                            return;
                        }
                        true
                    }
                    CacheIndex::Pending { .. } => false,
                }
            };
            if needs_reconcile {
                // Reconcile external deletions before evicting valid cached songs.
                self.reconcile_index(index);
            }
            let plan: Option<Vec<(SystemTime, u64, String)>> = {
                let guard = index.lock().unwrap_or_else(PoisonError::into_inner);
                match &*guard {
                    CacheIndex::Ready {
                        entries,
                        total_bytes,
                    } => {
                        if *total_bytes <= budget {
                            return;
                        }
                        let mut items: Vec<(SystemTime, u64, String)> = entries
                            .iter()
                            .map(|(id, meta)| (meta.modified, meta.size, id.clone()))
                            .collect();
                        items.sort_unstable_by_key(|(modified, ..)| *modified);
                        Some(items)
                    }
                    CacheIndex::Pending { .. } => None,
                }
            };
            if let Some(items) = plan {
                let mut total: u64 = items.iter().map(|(_, size, _)| *size).sum();
                for (_, size, id) in items {
                    if total <= budget {
                        break;
                    }
                    if let Some((audio, sidecar)) = self.paths(&id)
                        && !audio::in_use(&audio)
                        && self.remove_paths(&id, &audio, &sidecar)
                    {
                        total = total.saturating_sub(size);
                    }
                }
                return;
            }
        }
        self.prune_folder(budget);
    }

    /// `prune_to` by walking the folder, for before the index is ready.
    fn prune_folder(&self, budget: u64) {
        let remove = |song: &Path| {
            let id = song.file_stem().and_then(|id| id.to_str());
            !audio::in_use(song) && id.is_some_and(|id| self.remove(id))
        };
        settings::prune(&self.dir, budget, None, remove, is_song);
    }

    /// Every song but those playing or queued, and any still being written.
    /// Blocking.
    pub fn clear(&self) {
        let _tidying = tidying();
        // The folder, not the index, so nothing the index missed survives.
        self.prune_folder(0);
    }

    /// Run at startup: deletes what a crash left, temporary files and songs or
    /// sidecars without the other, unless their song is in use, and seeds the index.
    pub fn sweep(&self) {
        let _tidying = tidying();
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Some(index) = &self.index {
                    index
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .finish_sweep(HashMap::new());
                }
                return;
            }
            Err(_) => return,
        };
        let mut audio_files: HashMap<String, (PathBuf, u64, SystemTime)> = HashMap::new();
        let mut json_files: HashMap<String, (String, PathBuf)> = HashMap::new();
        let mut tmp_files: Vec<PathBuf> = Vec::new();
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|ft| ft.is_file()) {
                continue;
            }
            let path = entry.path();
            match path.extension().and_then(|x| x.to_str()) {
                Some("tmp") => tmp_files.push(path),
                Some("audio") => {
                    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                        let meta = entry.metadata().ok();
                        let len = meta.as_ref().map_or(0, |m| m.len());
                        let modified = meta
                            .and_then(|m| m.modified().ok())
                            .unwrap_or(SystemTime::UNIX_EPOCH);
                        audio_files.insert(stem.to_ascii_lowercase(), (path, len, modified));
                    }
                }
                Some("json") => {
                    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                        json_files.insert(stem.to_ascii_lowercase(), (stem.to_owned(), path));
                    }
                }
                _ => {}
            }
        }
        // A song started since launch writes its temporary files under
        // its song's name, then its sidecar after the rename.
        for path in tmp_files {
            let song = path
                .file_prefix()
                .map(|id| self.dir.join(id).with_extension("audio"));
            if !song.is_some_and(|song| audio::in_use(&song)) {
                let _ = std::fs::remove_file(&path);
            }
        }
        for (key, (audio_path, _, _)) in &audio_files {
            if !json_files.contains_key(key) && !audio::in_use(audio_path) {
                let _ = std::fs::remove_file(audio_path);
            }
        }
        let mut present: HashMap<String, CachedMeta> = HashMap::new();
        for (key, (id, sidecar_path)) in json_files {
            let Some((audio_path, audio_len, modified)) = audio_files.get(&key) else {
                let song = sidecar_path
                    .file_prefix()
                    .map(|prefix| self.dir.join(prefix).with_extension("audio"));
                if !song.is_some_and(|song| audio::in_use(&song)) {
                    let _ = std::fs::remove_file(&sidecar_path);
                }
                continue;
            };
            // A song is either indexed or deleted, so the index's budget and size stay true.
            let whole = api::is_video_id(&id)
                .then(|| settings::read_json::<Entry>(&sidecar_path))
                .flatten()
                .filter(|e| e.id == id && e.stream.size > 0 && *audio_len == e.stream.size);
            if let Some(entry) = whole {
                present.insert(
                    id,
                    CachedMeta {
                        size: *audio_len,
                        modified: *modified,
                        quality: entry.quality,
                        premium_path: entry.premium_path,
                        itag: entry.stream.itag,
                    },
                );
            } else if !audio::in_use(audio_path) {
                let _ = self.remove_paths(&id, audio_path, &sidecar_path);
            }
        }
        if let Some(index) = &self.index {
            index
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .finish_sweep(present);
        }
    }

    /// The bytes its songs take. O(1) once `sweep()` finishes seeding the index.
    pub fn size(&self) -> u64 {
        let _tidying = tidying();
        if let Some(index) = &self.index {
            let guard = index.lock().unwrap_or_else(PoisonError::into_inner);
            if let CacheIndex::Ready { total_bytes, .. } = &*guard {
                return *total_bytes;
            }
        }
        settings::size(&self.dir, is_song)
    }

    /// Whether `path` is one of its songs.
    pub fn owns(&self, path: &Path) -> bool {
        path.parent() == Some(self.dir.as_path())
    }

    fn remove_paths(&self, id: &str, audio: &Path, sidecar: &Path) -> bool {
        match std::fs::symlink_metadata(audio) {
            Ok(meta) if !meta.file_type().is_file() => return false,
            Ok(_) => {
                if let Err(e) = std::fs::remove_file(audio)
                    && e.kind() != std::io::ErrorKind::NotFound
                {
                    return false;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return false,
        }
        if std::fs::symlink_metadata(sidecar).is_ok_and(|m| m.file_type().is_file()) {
            let _ = std::fs::remove_file(sidecar);
        }
        if let Some(index) = &self.index {
            index
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(id);
        }
        true
    }

    /// Deletes `id`'s song, its audio first so a file still open keeps its
    /// sidecar; returns whether the song is gone. Blocking.
    pub fn remove(&self, id: &str) -> bool {
        let Some((audio, sidecar)) = self.paths(id) else {
            return false;
        };
        self.remove_paths(id, &audio, &sidecar)
    }

    /// `remove`, but never a song the player has open. Blocking.
    pub fn remove_if_unused(&self, id: &str) -> bool {
        let _tidying = tidying();
        let Some((audio, sidecar)) = self.paths(id) else {
            return false;
        };
        if audio::in_use(&audio) {
            return false;
        }
        self.remove_paths(id, &audio, &sidecar)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "zzLilyTest0";

    fn cache(name: &str) -> AudioCache {
        let dir = std::env::temp_dir().join(format!("lily-audio-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        AudioCache {
            dir,
            downloaded: |_| false,
            index: None,
        }
    }

    fn indexed_cache(name: &str) -> AudioCache {
        AudioCache {
            index: Some(Arc::new(Mutex::new(CacheIndex::pending()))),
            ..cache(name)
        }
    }

    fn stream(size: u64, asked: (Quality, bool)) -> ResolvedStream {
        ResolvedStream {
            url: "https://rr1.googlevideo.com/videoplayback?itag=251".into(),
            size,
            mime: "audio/webm".into(),
            itag: 251,
            asked: Some(asked),
            ..Default::default()
        }
    }

    const FREE: (Quality, bool) = (Quality::High, false);
    const PREMIUM: (Quality, bool) = (Quality::High, true);

    /// Hands `keep` `bytes` as a download would once whole.
    fn hand(keep: Keep, bytes: &[u8]) {
        let mut write = |file: &mut std::fs::File| std::io::Write::write_all(file, bytes);
        (keep.kept)(&mut write).unwrap();
    }

    fn kept_as(cache: &AudioCache, id: &str, bytes: &[u8], asked: (Quality, bool)) {
        hand(
            cache.keep(id, &stream(bytes.len() as u64, asked)).unwrap(),
            bytes,
        );
    }

    fn kept(cache: &AudioCache, bytes: &[u8], asked: (Quality, bool)) {
        kept_as(cache, ID, bytes, asked);
    }

    fn has(cache: &AudioCache, id: &str, (quality, premium): (Quality, bool)) -> bool {
        cache.find(id, quality, premium).is_some()
    }

    fn files(cache: &AudioCache) -> Vec<String> {
        let entries = std::fs::read_dir(&cache.dir).unwrap();
        let mut names: Vec<_> = (entries.map(|e| e.unwrap().file_name()))
            .map(|name| name.into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn plays_a_kept_song_only_as_it_was_kept() {
        let cache = cache("find");
        kept(&cache, &[1; 10], FREE);
        let found = cache.find(ID, Quality::High, false).unwrap();
        assert_eq!(found.file, Some(cache.dir.join(format!("{ID}.audio"))));
        assert_eq!((found.size, found.itag), (10, 251));
        assert_eq!(found.mime, "audio/webm");
        assert!(cache.owns(found.file.as_deref().unwrap()));
        assert!(has(&cache, ID, (Quality::Normal, false)), "a better copy");
        assert!(!has(&cache, ID, PREMIUM), "the Premium path now wanted");
        assert!(has(&cache, ID, FREE), "still kept");
        assert!(!has(&cache, &ID.to_lowercase(), FREE), "another song");
        assert!(!has(&cache, "../../x.json", FREE));

        kept(&cache, &[1; 10], PREMIUM);
        assert!(has(&cache, ID, FREE), "kept through it, either way");
        assert!(has(&cache, ID, PREMIUM));
        let _ = std::fs::remove_dir_all(&cache.dir);
    }

    #[test]
    fn a_worse_copy_neither_plays_for_nor_replaces_a_better() {
        let cache = cache("better");
        const LOW: (Quality, bool) = (Quality::Low, false);
        const NORMAL: (Quality, bool) = (Quality::Normal, false);
        kept(&cache, &[1; 4], LOW);
        assert!(!has(&cache, ID, FREE), "low is worse than free high");
        kept(&cache, &[1; 5], NORMAL);
        assert!(has(&cache, ID, FREE), "free high shares the normal tier");
        assert!(!has(&cache, ID, PREMIUM), "normal is worse than premium");
        kept(&cache, &[1; 10], PREMIUM);
        kept(&cache, &[1; 6], NORMAL);
        kept(&cache, &[1; 7], FREE);
        let found = cache.find(ID, Quality::Low, false).unwrap();
        assert_eq!(found.size, 10, "the Premium copy stays");
        assert_eq!(files(&cache).len(), 2, "one copy");
        let _ = std::fs::remove_dir_all(&cache.dir);
    }

    #[test]
    fn a_copy_that_failed_to_play_is_refused_until_replaced() {
        let cache = cache("failed");
        // The failing stream's own keep, finishing after its failure.
        let keep = cache.keep(ID, &stream(10, PREMIUM)).unwrap();
        cache.failed_to_play(ID);
        hand(keep, &[1; 10]);
        assert!(!has(&cache, ID, FREE));
        let held = cache.holding(ID, &stream(10, FREE));
        assert_eq!(held, None, "not to Downloads");
        assert_eq!(files(&cache).len(), 2, "left for a new copy to replace");
        kept(&cache, &[1; 8], FREE);
        assert_eq!(cache.find(ID, Quality::High, false).unwrap().size, 8);
        let _ = std::fs::remove_dir_all(&cache.dir);
    }

    #[test]
    fn find_any_takes_any_quality_and_path_but_refuses_a_failed_copy() {
        let cache = cache("find-any");
        kept(&cache, &[1; 5], (Quality::Low, false));
        assert!(cache.find(ID, Quality::High, true).is_none());
        let found = cache.find_any(ID).unwrap();
        assert_eq!(found.size, 5);
        assert_eq!(found.file, Some(cache.dir.join(format!("{ID}.audio"))));

        cache.failed_to_play(ID);
        assert!(cache.find_any(ID).is_none());
        let _ = std::fs::remove_dir_all(&cache.dir);
    }

    #[test]
    fn a_kept_song_of_the_wrong_length_is_dropped() {
        let cache = cache("length");
        kept(&cache, &[1; 10], FREE);
        let audio = cache.dir.join(format!("{ID}.audio"));
        std::fs::write(&audio, [1; 9]).unwrap();
        let writing = audio::InUse::new(&audio);
        assert!(!has(&cache, ID, FREE), "cut short");
        assert_eq!(files(&cache).len(), 2, "or a new copy, its sidecar to come");
        drop(writing);
        assert!(!has(&cache, ID, FREE));
        assert!(files(&cache).is_empty(), "both files gone");
        let _ = std::fs::remove_dir_all(&cache.dir);
    }

    #[test]
    fn keeps_only_what_can_be_trusted_and_fits() {
        let cache = cache("keep");
        let keeps = |id: &str, stream: &ResolvedStream| cache.keep(id, stream).is_some();
        assert!(keeps(ID, &stream(10, FREE)));
        assert!(!keeps(ID, &stream(0, FREE)), "no length");
        assert!(!keeps(ID, &stream(budget() + 1, FREE)), "past the budget");
        let mut other = stream(10, FREE);
        other.asked = None;
        assert!(!keeps(ID, &other), "not resolved to play");
        assert!(!keeps("C:\\music\\a.flac", &stream(10, FREE)));
        assert!(
            !cache.dir.exists(),
            "nothing written until handed the stream"
        );
    }

    #[test]
    fn never_keeps_a_song_downloaded() {
        let cache = AudioCache {
            downloaded: |_| true,
            ..cache("downloaded")
        };
        kept(&cache, &[1; 10], FREE);
        assert!(!cache.dir.exists(), "nothing written");
    }

    #[test]
    fn hands_over_only_the_same_encode_to_download() {
        let cache = cache("hand-over");
        kept(&cache, &[1; 10], FREE);
        let other = ResolvedStream {
            itag: 140,
            ..stream(10, FREE)
        };
        assert_eq!(cache.holding(ID, &other), None, "another format");
        assert_eq!(cache.holding(ID, &stream(11, FREE)), None, "another length");
        assert_eq!(cache.holding("aaaaaaaaaaa", &stream(10, FREE)), None);
        let held = cache.holding(ID, &stream(10, FREE));
        assert_eq!(held, Some(cache.dir.join(format!("{ID}.audio"))));
        std::fs::write(held.unwrap(), [1; 9]).unwrap();
        assert_eq!(cache.holding(ID, &stream(10, FREE)), None, "cut short");
        let _ = std::fs::remove_dir_all(&cache.dir);
    }

    #[test]
    fn prunes_a_song_with_its_sidecar() {
        let cache = cache("prune");
        kept(&cache, &[1; 10], FREE);
        kept_as(&cache, "aaaaaaaaaaa", &[1; 10], FREE);
        let _playing = audio::InUse::new(&cache.dir.join("aaaaaaaaaaa.audio"));
        cache.prune_to(15);
        assert!(!has(&cache, ID, FREE), "one went");
        assert_eq!(files(&cache).len(), 2, "with its sidecar");
        cache.prune_to(0);
        assert!(has(&cache, "aaaaaaaaaaa", FREE), "never one in use");
        let _ = std::fs::remove_dir_all(&cache.dir);
    }

    #[test]
    fn sweeps_away_what_a_crash_left() {
        let cache = cache("sweep");
        kept(&cache, &[1; 10], FREE);
        let write = |name: &str| std::fs::write(cache.dir.join(name), [0; 4]).unwrap();
        let left = [
            "bbbbbbbbbbb.json",
            "ccccccccccc.audio",
            "ddddddddddd.4.tmp",
            "notes.txt",
        ];
        left.into_iter().for_each(write);
        // A song started since launch, its temporary file and then its rename.
        let writing = ["fffffffffff.6.tmp", "ggggggggggg.audio"];
        writing.into_iter().for_each(write);
        let _held = ["fffffffffff", "ggggggggggg"]
            .map(|id| audio::InUse::new(&cache.dir.join(format!("{id}.audio"))));
        cache.sweep();
        let (audio, sidecar) = (format!("{ID}.audio"), format!("{ID}.json"));
        let rest = [writing[0], writing[1], "notes.txt"].map(String::from);
        assert_eq!(files(&cache), [&rest[..], &[audio, sidecar]].concat());
        for name in writing {
            let _ = std::fs::remove_file(cache.dir.join(name));
        }
        assert_eq!(cache.size(), 10, "songs only");
        write("eeeeeeeeeee.5.tmp");
        cache.clear();
        assert_eq!(cache.size(), 0);
        assert!(!has(&cache, ID, FREE));
        let still = ["eeeeeeeeeee.5.tmp", "notes.txt"];
        assert_eq!(files(&cache), still, "one still being written stays");
        let _ = std::fs::remove_dir_all(&cache.dir);
    }

    #[test]
    fn tracks_cached_ids_in_index_and_lists_complete_ids() {
        let cache = indexed_cache("index");
        assert!(cache.may_hold(ID), "before sweep falls back to disk");
        assert!(cache.ready_complete_ids().is_none(), "index still pending");
        assert!(!cache.may_hold("../bad"), "invalid video ID rejected");

        // Fresh empty dir still seeds an empty index on sweep.
        cache.sweep();
        assert!(!cache.may_hold(ID));
        assert!(cache.complete_ids().is_empty());

        kept(&cache, &[1; 10], FREE);
        kept_as(&cache, "aaaaaaaaaaa", &[2; 12], PREMIUM);
        assert!(cache.may_hold(ID));
        assert!(cache.may_hold("aaaaaaaaaaa"));
        assert!(!cache.may_hold("bbbbbbbbbbb"));

        // Orphan sidecar and failed copy are excluded from complete_ids.
        std::fs::write(cache.dir.join("ccccccccccc.json"), "{}").unwrap();
        cache.failed_to_play("aaaaaaaaaaa");
        assert!(!cache.may_hold("aaaaaaaaaaa"));

        assert_eq!(cache.complete_ids(), HashSet::from([ID.to_owned()]));

        assert!(cache.remove(ID));
        assert!(!cache.may_hold(ID));
        assert!(cache.complete_ids().is_empty());
        let _ = std::fs::remove_dir_all(&cache.dir);
    }

    #[test]
    fn complete_ids_validates_sidecars_and_lengths_on_disk_and_reuses_ready_index() {
        let unindexed = cache("complete-disk");
        kept(&unindexed, &[1; 10], FREE);
        kept_as(&unindexed, "eeeeeeeeeee", &[2; 10], PREMIUM);
        // Corrupt sidecar, truncated audio, mismatched sidecar ID and stray files must all drop.
        std::fs::write(unindexed.dir.join("ccccccccccc.json"), "{}").unwrap();
        std::fs::write(unindexed.dir.join("ccccccccccc.audio"), [1; 4]).unwrap();
        kept_as(&unindexed, "ddddddddddd", &[3; 10], FREE);
        std::fs::write(unindexed.dir.join("ddddddddddd.audio"), [3; 5]).unwrap();
        std::fs::write(unindexed.dir.join("not-an-id.json"), "{}").unwrap();
        unindexed.failed_to_play("eeeeeeeeeee");

        assert!(unindexed.ready_complete_ids().is_none());
        assert_eq!(unindexed.complete_ids(), HashSet::from([ID.to_owned()]));

        // Sweeping an indexed cache over the same folder skips corrupt/truncated files too.
        let indexed = AudioCache {
            dir: unindexed.dir.clone(),
            downloaded: |_| false,
            index: Some(Arc::new(Mutex::new(CacheIndex::pending()))),
        };
        kept_as(&indexed, "fffffffffff", &[4; 8], FREE);
        std::fs::write(indexed.dir.join("ggggggggggg.json"), "{}").unwrap();
        std::fs::write(indexed.dir.join("ggggggggggg.audio"), [5; 8]).unwrap();
        indexed.sweep();
        let expected = HashSet::from([ID.to_owned(), "fffffffffff".to_owned()]);
        assert_eq!(indexed.ready_complete_ids(), Some(expected.clone()));
        assert_eq!(indexed.complete_ids(), expected);
        assert!(
            !indexed.dir.join("ccccccccccc.audio").exists(),
            "unreadable sidecar's song goes"
        );
        assert_eq!(
            indexed.size(),
            settings::size(&indexed.dir, is_song),
            "the index counts every song left"
        );

        indexed.clear();
        assert!(indexed.complete_ids().is_empty());
        let _ = std::fs::remove_dir_all(&indexed.dir);
    }

    #[test]
    fn pending_index_keeps_concurrent_adds_and_removals_across_sweep() {
        let meta = |size| CachedMeta {
            size,
            modified: SystemTime::UNIX_EPOCH,
            quality: Quality::High,
            premium_path: false,
            itag: 251,
        };
        let mut idx = CacheIndex::pending();
        idx.insert("added111111".into(), meta(10));
        idx.remove("deleted1111");
        assert!(idx.may_hold("added111111"));
        assert!(!idx.may_hold("deleted1111"));
        assert!(idx.may_hold("unknown1111"), "still pending");

        // Sweep saw deleted1111 and kept1111111 on disk, missed added111111.
        let present = HashMap::from([
            ("deleted1111".into(), meta(20)),
            ("kept1111111".into(), meta(30)),
        ]);
        idx.finish_sweep(present);
        assert!(idx.may_hold("added111111"));
        assert!(idx.may_hold("kept1111111"));
        assert!(!idx.may_hold("deleted1111"));
        assert!(!idx.may_hold("unknown1111"));
        assert!(matches!(
            idx,
            CacheIndex::Ready {
                total_bytes: 40,
                ..
            }
        ));

        // Re-adding after remove before sweep also wins over stale removal.
        let mut idx2 = CacheIndex::pending();
        idx2.remove("readded1111");
        idx2.insert("readded1111".into(), meta(15));
        idx2.finish_sweep(HashMap::new());
        assert!(idx2.may_hold("readded1111"));
        assert!(matches!(
            idx2,
            CacheIndex::Ready {
                total_bytes: 15,
                ..
            }
        ));
    }

    #[test]
    fn shifts_legacy_premium_path_free_itag_loudness_once() {
        let cache = cache("legacy-loudness");
        let legacy_web_free = ResolvedStream {
            loudness_db: Some(-3.0),
            levelled: None,
            ..stream(10, PREMIUM)
        };
        hand(cache.keep(ID, &legacy_web_free).unwrap(), &[1; 10]);
        let found = cache.find(ID, Quality::High, true).unwrap();
        assert_eq!(found.loudness_db, Some(4.0));
        assert_eq!(found.levelled, Some(true));
        assert_eq!(found.levelled_loudness_db(), Some(4.0), "no double shift");

        // Already-levelled premium_path entry stays untouched.
        let levelled_web = ResolvedStream {
            loudness_db: Some(4.0),
            levelled: Some(true),
            ..stream(10, PREMIUM)
        };
        hand(cache.keep("aaaaaaaaaaa", &levelled_web).unwrap(), &[1; 10]);
        let found = cache.find("aaaaaaaaaaa", Quality::High, true).unwrap();
        assert_eq!(found.loudness_db, Some(4.0));

        // Legacy free-path entry (not from web client) is not shifted.
        let legacy_free = ResolvedStream {
            loudness_db: Some(-3.0),
            levelled: None,
            ..stream(10, FREE)
        };
        hand(cache.keep("bbbbbbbbbbb", &legacy_free).unwrap(), &[1; 10]);
        let found = cache.find("bbbbbbbbbbb", Quality::High, false).unwrap();
        assert_eq!(found.loudness_db, Some(-3.0));
        let _ = std::fs::remove_dir_all(&cache.dir);
    }

    #[test]
    fn non_premium_high_and_normal_share_cache_tier() {
        let cache = cache("tier-collapse");
        let normal = stream(10, (Quality::Normal, false));
        hand(cache.keep(ID, &normal).unwrap(), &[1; 10]);
        assert!(
            cache.find(ID, Quality::High, false).is_some(),
            "free High hits Normal copy"
        );
        assert!(
            cache.find(ID, Quality::High, true).is_none(),
            "Premium High still requires a Premium copy"
        );

        // Legacy `(Quality::High, false)` sidecar must not block a `(Quality::Normal, true)` copy.
        let legacy_id = "legacy11111";
        let (audio, sidecar) = cache.paths(legacy_id).unwrap();
        std::fs::write(&audio, [1; 10]).unwrap();
        let legacy = Entry {
            id: legacy_id.into(),
            stream: stream(10, (Quality::High, false)),
            quality: Quality::High,
            premium_path: false,
        };
        assert!(settings::save_json(&sidecar, &legacy, "legacy test"));
        kept_as(&cache, legacy_id, &[2; 12], (Quality::Normal, true));
        let found = cache.find(legacy_id, Quality::Normal, true).unwrap();
        assert_eq!(found.size, 12, "Premium Normal replaced legacy free High");
        let _ = std::fs::remove_dir_all(&cache.dir);
    }

    #[test]
    fn remove_if_unused_guards_in_use_and_locked_audio_before_sidecar_and_index() {
        use std::os::windows::fs::OpenOptionsExt;

        let cache = indexed_cache("remove-unused");
        cache.sweep();
        kept(&cache, &[1; 10], FREE);
        let (audio, sidecar) = cache.paths(ID).unwrap();
        assert!(cache.may_hold(ID));
        assert!(!cache.remove_if_unused("../evil"));

        // active InUse guard keeps audio, sidecar, and index intact
        let active = audio::InUse::new(&audio);
        assert!(!cache.remove_if_unused(ID));
        assert!(audio.exists() && sidecar.exists() && cache.may_hold(ID));
        drop(active);

        // open handle without FILE_SHARE_DELETE triggers a sharing violation on audio
        let locked = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&audio)
            .unwrap();
        assert!(!cache.remove_if_unused(ID));
        assert!(audio.exists() && sidecar.exists() && cache.may_hold(ID));
        assert!(!cache.remove(ID));
        assert!(audio.exists() && sidecar.exists() && cache.may_hold(ID));
        drop(locked);

        assert!(cache.remove_if_unused(ID));
        assert!(!audio.exists() && !sidecar.exists() && !cache.may_hold(ID));

        // when audio was already moved away, remove still cleans up the sidecar and index
        kept_as(&cache, "aaaaaaaaaaa", &[2; 8], FREE);
        let (moved_audio, moved_sidecar) = cache.paths("aaaaaaaaaaa").unwrap();
        std::fs::remove_file(&moved_audio).unwrap();
        assert!(cache.remove("aaaaaaaaaaa"), "gone counts as removed");
        assert!(!moved_sidecar.exists() && !cache.may_hold("aaaaaaaaaaa"));
        let _ = std::fs::remove_dir_all(&cache.dir);
    }

    #[test]
    fn find_updates_in_memory_lru_within_hourly_touch_window() {
        let cache = indexed_cache("lru-touch");
        cache.sweep();
        kept_as(&cache, "older111111", &[1; 10], FREE);
        kept_as(&cache, "newer222222", &[2; 10], FREE);
        // Age `older111111` in memory by 5 minutes (still inside the 1-hour disk touch window).
        let now = SystemTime::now();
        {
            let mut guard = cache.index.as_ref().unwrap().lock().unwrap();
            guard.touch("older111111", now - Duration::from_secs(300));
            guard.touch("newer222222", now - Duration::from_secs(60));
        }
        // Playing `older111111` must refresh its in-memory LRU timestamp even when disk touch skips.
        assert!(cache.find("older111111", Quality::High, false).is_some());
        cache.prune_to(10);
        assert!(
            cache.find("older111111", Quality::High, false).is_some(),
            "just-played song stays"
        );
        assert!(
            cache.find("newer222222", Quality::High, false).is_none(),
            "unplayed song is evicted first"
        );
        let _ = std::fs::remove_dir_all(&cache.dir);
    }

    #[test]
    fn sweep_whole_and_clear_ignore_directories() {
        let cache = indexed_cache("regular-only");
        std::fs::create_dir_all(&cache.dir).unwrap();
        let dir_audio = cache.dir.join("aaaaaaaaaaa.audio");
        let dir_json = cache.dir.join("bbbbbbbbbbb.json");
        let dir_tmp = cache.dir.join("ccccccccccc.1.tmp");
        std::fs::create_dir(&dir_audio).unwrap();
        std::fs::create_dir(&dir_json).unwrap();
        std::fs::create_dir(&dir_tmp).unwrap();
        // Matching sidecar beside a directory named like an audio file must not trigger removal.
        let sidecar = cache.dir.join("aaaaaaaaaaa.json");
        let entry = Entry {
            id: "aaaaaaaaaaa".into(),
            stream: stream(10, FREE),
            quality: Quality::High,
            premium_path: false,
        };
        assert!(settings::save_json(&sidecar, &entry, "dir test"));
        assert!(cache.whole("aaaaaaaaaaa").is_none());
        assert!(dir_audio.is_dir() && sidecar.exists());

        kept(&cache, &[1; 10], FREE);
        cache.sweep();
        assert!(dir_audio.is_dir() && dir_json.is_dir() && dir_tmp.is_dir());
        assert_eq!(cache.size(), 10);

        cache.clear();
        assert_eq!(cache.size(), 0);
        assert!(dir_audio.is_dir() && dir_json.is_dir() && dir_tmp.is_dir());
        let _ = std::fs::remove_dir_all(&cache.dir);
    }

    #[test]
    fn prune_reconciles_external_deletions_before_evicting_valid_songs() {
        let cache = indexed_cache("reconcile");
        cache.sweep();
        kept_as(&cache, "song1111111", &[1; 10], FREE);
        kept_as(&cache, "song2222222", &[2; 10], FREE);
        kept_as(&cache, "song3333333", &[3; 10], FREE);
        assert_eq!(cache.size(), 30);

        // External deletion frees 10 bytes without notifying the in-memory index.
        std::fs::remove_file(cache.dir.join("song3333333.audio")).unwrap();
        cache.prune_to(20);

        assert_eq!(cache.size(), 20);
        assert!(cache.find("song1111111", Quality::High, false).is_some());
        assert!(cache.find("song2222222", Quality::High, false).is_some());
        let _ = std::fs::remove_dir_all(&cache.dir);
    }
}
