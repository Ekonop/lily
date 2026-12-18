//! Disk LRU cache for fetched song lyrics so replays skip network lookups.

use std::{
    collections::BTreeMap,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use serde::{Deserialize, Serialize};

use crate::{api, settings};

// Entries are gzipped on disk, so keeping more songs avoids thrashing larger libraries.
const MAX_ENTRIES: usize = 2_000;
const MAX_REMOVED: usize = 256;
const HIT_TTL_SECS: u64 = 30 * 24 * 60 * 60;
const MISS_TTL_SECS: u64 = 7 * 24 * 60 * 60;
const MAX_FUTURE_SKEW_SECS: u64 = 3_600;
const TOUCH_INTERVAL_SECS: u64 = 3_600;
const MAX_FILE_BYTES: u64 = 4 << 20;
const GZIP_MIN_BYTES: usize = 512;
const PRUNE_EVERY: u64 = 20;

/// Songs dropped lately, by the generation they were dropped at.
struct Removed {
    entries: BTreeMap<String, u64>,
    forgotten: u64,
    /// When the folder was last emptied; only cache files heed it, not lyrics
    /// kept beside downloads.
    emptied: u64,
}

impl Removed {
    const fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            forgotten: 0,
            emptied: 0,
        }
    }

    fn record(&mut self, id: &str, at: u64, cap: usize) {
        self.entries.insert(id.to_owned(), at);
        while self.entries.len() > cap {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|&(_, &recorded_at)| recorded_at)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&oldest) {
                self.forgotten = self.forgotten.max(evicted);
            }
        }
    }

    // Deliberately over-cautious: past the cap, any write older than the newest drop
    // forgotten is refused, costing at worst a cache miss.
    fn rejects(&self, id: &str, expected_gen: u64) -> bool {
        self.forgotten > expected_gen || self.entries.get(id).is_some_and(|&at| at > expected_gen)
    }
}

/// Drops are noted under `removed` alone, so the UI thread never waits on `io`'s disk writes.
struct Gate {
    removed: Mutex<Removed>,
    io: Mutex<()>,
}

impl Gate {
    const fn new() -> Self {
        Self {
            removed: Mutex::new(Removed::new()),
            io: Mutex::new(()),
        }
    }
}

static GENERATION: AtomicU64 = AtomicU64::new(1);
static GATE: Gate = Gate::new();
static WRITES_SINCE_PRUNE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedLyrics {
    pub fetched_at: u64,
    pub whole: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<(api::lyrics::Source, String)>,
    pub lyrics: Vec<api::Lyrics>,
}

/// `CachedLyrics` borrowed, so a write serialises without cloning the lyrics.
#[derive(Serialize)]
struct CachedLyricsRef<'a> {
    fetched_at: u64,
    whole: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    record: Option<(api::lyrics::Source, &'a str)>,
    lyrics: &'a [api::Lyrics],
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub fn dir() -> PathBuf {
    settings::data_dir().join("lyrics")
}

fn path_in(base: &Path, id: &str) -> Option<PathBuf> {
    api::is_video_id(id).then(|| base.join(format!("{id}.json")))
}

/// Snapshot generation before a lyrics fetch, so a write for a song `remove`d since is dropped.
pub fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

/// Loads valid, non-expired cached lyrics for `id`, bumping `mtime` for LRU order.
pub fn get(id: &str) -> Option<CachedLyrics> {
    get_in(&dir(), id, unix_now())
}

enum ReadOutcome {
    Fresh { entry: CachedLyrics, touch: bool },
    NotFound,
    InvalidOrStale,
}

fn get_in(base: &Path, id: &str, now: u64) -> Option<CachedLyrics> {
    let path = path_in(base, id)?;
    match read_fresh(&path, now) {
        ReadOutcome::Fresh { entry, touch } => {
            if touch {
                settings::touch(&path);
            }
            return Some(entry);
        }
        ReadOutcome::NotFound => return None,
        ReadOutcome::InvalidOrStale => {}
    }
    if path.is_file() {
        // writes swap files in under io, so a fresh one may have landed since the read
        let _io = GATE.io.lock().unwrap_or_else(PoisonError::into_inner);
        if !matches!(read_fresh(&path, now), ReadOutcome::Fresh { .. }) {
            let _ = std::fs::remove_file(&path);
        }
    }
    None
}

fn read_fresh(path: &Path, now: u64) -> ReadOutcome {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return ReadOutcome::NotFound,
        Err(_) => return ReadOutcome::InvalidOrStale,
    };
    let Ok(meta) = file.metadata() else {
        return ReadOutcome::InvalidOrStale;
    };
    if meta.len() > MAX_FILE_BYTES {
        return ReadOutcome::InvalidOrStale;
    }
    let touch = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .is_none_or(|d| now.saturating_sub(d.as_secs()) >= TOUCH_INTERVAL_SECS);
    let mut raw = Vec::with_capacity(meta.len() as usize);
    if file.take(MAX_FILE_BYTES + 1).read_to_end(&mut raw).is_err()
        || raw.len() as u64 > MAX_FILE_BYTES
    {
        return ReadOutcome::InvalidOrStale;
    }
    let mut inflated = Vec::new();
    let slice = if raw.starts_with(&[0x1F, 0x8B]) {
        if GzDecoder::new(&raw[..])
            .take(MAX_FILE_BYTES + 1)
            .read_to_end(&mut inflated)
            .is_err()
            || inflated.len() as u64 > MAX_FILE_BYTES
        {
            return ReadOutcome::InvalidOrStale;
        }
        inflated.as_slice()
    } else {
        raw.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&raw)
    };
    let Ok(entry) = serde_json::from_slice::<CachedLyrics>(slice) else {
        return ReadOutcome::InvalidOrStale;
    };
    let valid_lines = entry.lyrics.iter().all(api::Lyrics::within_limits);
    let ttl = if entry.lyrics.is_empty() {
        MISS_TTL_SECS
    } else {
        HIT_TTL_SECS
    };
    let skew_ok = entry.fetched_at <= now.saturating_add(MAX_FUTURE_SKEW_SECS);
    let fresh = entry.fetched_at > 0 && skew_ok && now.saturating_sub(entry.fetched_at) < ttl;
    if valid_lines && fresh {
        ReadOutcome::Fresh { entry, touch }
    } else {
        ReadOutcome::InvalidOrStale
    }
}

/// Drops `id`'s writes from before now and returns the generation for the
/// caller's own, without waiting on disk writes under way.
pub fn invalidate(id: &str) -> u64 {
    invalidate_in(id, &GATE, MAX_REMOVED)
}

fn invalidate_in(id: &str, gate: &Gate, cap: usize) -> u64 {
    let mut removed = gate.removed.lock().unwrap_or_else(PoisonError::into_inner);
    let at = GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    removed.record(id, at, cap);
    at
}

/// Refuses every cache file fetched before now, once any under way has landed,
/// so emptying the folder next can't be undone by a fetch in flight.
pub fn refuse_older_writes() {
    refuse_older_writes_in(&GATE);
}

fn refuse_older_writes_in(gate: &Gate) {
    let _io = gate.io.lock().unwrap_or_else(PoisonError::into_inner);
    let mut removed = gate.removed.lock().unwrap_or_else(PoisonError::into_inner);
    removed.emptied = GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
}

/// Runs `op` in turn with the cache's writes, unless `id` was dropped after `expected_gen`.
pub fn if_current<R>(id: &str, expected_gen: u64, op: impl FnOnce() -> R) -> Option<R> {
    if_current_in(id, expected_gen, &GATE, op)
}

fn if_current_in<R>(id: &str, expected_gen: u64, gate: &Gate, op: impl FnOnce() -> R) -> Option<R> {
    let _io = gate.io.lock().unwrap_or_else(PoisonError::into_inner);
    let rejected = {
        let removed = gate.removed.lock().unwrap_or_else(PoisonError::into_inner);
        removed.rejects(id, expected_gen)
    };
    if rejected {
        return None;
    }
    Some(op())
}

/// Persists `lyrics` for `id` unless it was dropped after `expected_gen`,
/// pruning past `MAX_ENTRIES`.
pub fn put(id: &str, lyrics: &[api::Lyrics], whole: bool, expected_gen: u64) -> bool {
    put_unless_removed(&dir(), id, lyrics, whole, None, expected_gen, &GATE)
}

/// As `put`, for lyrics from a search result picked by hand.
pub fn put_record(
    id: &str,
    source: api::lyrics::Source,
    record: &str,
    lyrics: &[api::Lyrics],
    expected_gen: u64,
) -> bool {
    put_record_in(&dir(), id, source, record, lyrics, expected_gen, &GATE)
}

fn put_record_in(
    base: &Path,
    id: &str,
    source: api::lyrics::Source,
    record: &str,
    lyrics: &[api::Lyrics],
    expected_gen: u64,
    gate: &Gate,
) -> bool {
    put_unless_removed(
        base,
        id,
        lyrics,
        true,
        Some((source, record)),
        expected_gen,
        gate,
    )
}

fn put_unless_removed(
    base: &Path,
    id: &str,
    lyrics: &[api::Lyrics],
    whole: bool,
    record: Option<(api::lyrics::Source, &str)>,
    expected_gen: u64,
    gate: &Gate,
) -> bool {
    let Some(path) = path_in(base, id) else {
        return false;
    };
    if !lyrics.iter().all(api::Lyrics::within_limits) {
        return false;
    }
    let entry = CachedLyricsRef {
        fetched_at: unix_now(),
        whole,
        record,
        lyrics,
    };
    let Ok(json) = serde_json::to_vec(&entry) else {
        return false;
    };
    let bytes = if json.len() > GZIP_MIN_BYTES {
        let mut encoder = GzEncoder::new(Vec::with_capacity(json.len() / 2), Compression::fast());
        if encoder.write_all(&json).is_ok()
            && let Ok(compressed) = encoder.finish()
            && compressed.len() < json.len()
        {
            compressed
        } else {
            json
        }
    } else {
        json
    };
    if std::fs::create_dir_all(base).is_err() {
        return false;
    }
    let written = if_current_in(id, expected_gen, gate, || {
        let removed = gate.removed.lock().unwrap_or_else(PoisonError::into_inner);
        if removed.emptied > expected_gen {
            return false;
        }
        drop(removed);
        match settings::write_atomic(&path, &bytes) {
            Ok(()) => true,
            Err(e) => {
                log::warn!("could not save the lyrics cache: {e}");
                false
            }
        }
    })
    .unwrap_or(false);
    if !written {
        return false;
    }
    let n = WRITES_SINCE_PRUNE.fetch_add(1, Ordering::Relaxed) + 1;
    // Reset even when a file stays locked, so a failed prune waits another round.
    if n >= PRUNE_EVERY {
        WRITES_SINCE_PRUNE.store(0, Ordering::Relaxed);
        prune_in(base, MAX_ENTRIES);
    }
    true
}

/// Deletes `id`'s cached lyrics and runs `extra`, unless it was dropped after `expected_gen`.
pub fn remove_if_current(id: &str, expected_gen: u64, extra: impl FnOnce()) -> bool {
    remove_if_current_in(&dir(), id, expected_gen, &GATE, extra)
}

fn remove_if_current_in(
    base: &Path,
    id: &str,
    expected_gen: u64,
    gate: &Gate,
    extra: impl FnOnce(),
) -> bool {
    if_current_in(id, expected_gen, gate, || {
        if let Some(path) = path_in(base, id) {
            let _ = std::fs::remove_file(path);
        }
        extra();
    })
    .is_some()
}

/// Removes stray `.tmp` files and trims cached files past `MAX_ENTRIES` at startup.
pub fn sweep() {
    sweep_in(&dir(), MAX_ENTRIES);
}

fn sweep_in(base: &Path, max_entries: usize) {
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "tmp") {
            let _ = std::fs::remove_file(path);
        }
    }
    prune_in(base, max_entries);
}

fn prune_in(base: &Path, max_entries: usize) {
    settings::prune_count(base, max_entries, |path| {
        path.extension().is_some_and(|e| e == "json")
    });
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
        thread,
        time::Duration,
    };

    use super::*;

    fn write_at(base: &Path, id: &str, lyrics: &[api::Lyrics], fetched_at: u64) {
        let entry = CachedLyricsRef {
            fetched_at,
            whole: true,
            record: None,
            lyrics,
        };
        let bytes = serde_json::to_vec(&entry).unwrap();
        std::fs::write(base.join(format!("{id}.json")), bytes).unwrap();
    }

    fn remove_in(base: &Path, id: &str, gate: &Gate, cap: usize) -> u64 {
        let at = invalidate_in(id, gate, cap);
        remove_if_current_in(base, id, at, gate, || {});
        at
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("lily-lyrics-cache-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn honours_hit_and_miss_ttls_and_rejects_future_clock_skew() {
        let dir = temp_dir("ttl");
        let hit = vec![api::Lyrics::plain("Hello world", "Source: YouTube".into())];
        let now = 1_750_000_000;

        write_at(&dir, "dQw4w9WgXcQ", &hit, now);
        assert!(get_in(&dir, "dQw4w9WgXcQ", now + HIT_TTL_SECS - 1).is_some());
        assert!(get_in(&dir, "dQw4w9WgXcQ", now + HIT_TTL_SECS).is_none());

        // Miss entries expire after 7 days instead of 30.
        write_at(&dir, "kJQP7kiw5Fk", &[], now);
        assert!(get_in(&dir, "kJQP7kiw5Fk", now + MISS_TTL_SECS - 1).is_some());
        assert!(get_in(&dir, "kJQP7kiw5Fk", now + MISS_TTL_SECS).is_none());
        assert!(!dir.join("kJQP7kiw5Fk.json").exists());

        // Far-future timestamps are treated as stale and cleaned up.
        write_at(&dir, "9bZkp7q19f0", &hit, now + MAX_FUTURE_SKEW_SECS + 10);
        assert!(get_in(&dir, "9bZkp7q19f0", now).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn removing_one_song_drops_only_its_writes_in_flight() {
        let dir = temp_dir("remove");
        let gate = Gate::new();
        let hit = vec![api::Lyrics::plain("Hello", "Source: YouTube".into())];
        let put = |id, at| put_unless_removed(&dir, id, &hit, true, None, at, &gate);
        let before = generation();
        remove_in(&dir, "rmvdsongaaa", &gate, MAX_REMOVED);
        assert!(!put("rmvdsongaaa", before));
        assert!(put("keptsongbbb", before));
        assert!(!dir.join("rmvdsongaaa.json").exists());
        assert!(dir.join("keptsongbbb.json").exists());
        // a fetch started after the drop still saves
        assert!(put("rmvdsongaaa", generation()));
        assert!(dir.join("rmvdsongaaa.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn emptying_refuses_every_older_write_in_flight() {
        let dir = temp_dir("empty");
        let gate = Gate::new();
        let hit = vec![api::Lyrics::plain("Hello", "Source: YouTube".into())];
        let put = |id, at| put_unless_removed(&dir, id, &hit, true, None, at, &gate);
        let before = generation();
        refuse_older_writes_in(&gate);
        assert!(!put("songaaaaaaa", before));
        assert!(!dir.join("songaaaaaaa.json").exists());
        let kept = if_current_in("songaaaaaaa", before, &gate, || ());
        assert!(kept.is_some(), "lyrics beside a download still keep");
        assert!(put("songaaaaaaa", generation()), "fetched after");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn forgotten_watermark_refuses_stale_evicted_and_unseen_writes() {
        let dir = temp_dir("forgotten");
        let gate = Gate::new();
        let hit = vec![api::Lyrics::plain("Hello", "Source: YouTube".into())];
        let before = generation();

        remove_in(&dir, "songaaaaaaa", &gate, 2);
        let after_a = generation();
        remove_in(&dir, "songbbbbbbb", &gate, 2);
        remove_in(&dir, "songccccccc", &gate, 2);

        {
            let guard = gate.removed.lock().unwrap();
            assert_eq!(guard.entries.len(), 2);
            assert!(guard.forgotten > before && guard.forgotten <= after_a);
        }

        // both the evicted id and an unseen id from before the watermark get turned away
        let put = |id, at| put_unless_removed(&dir, id, &hit, true, None, at, &gate);
        assert!(!put("songaaaaaaa", before));
        assert!(!put("songddddddd", before));
        assert!(!put("songbbbbbbb", after_a));
        assert!(!dir.join("songaaaaaaa.json").exists());
        assert!(!dir.join("songddddddd.json").exists());
        assert!(!dir.join("songbbbbbbb.json").exists());

        // a fetch from after the evicted drop still saves for an untouched id
        assert!(put("songddddddd", after_a));
        assert!(dir.join("songddddddd.json").exists());

        let fresh = generation();
        assert!(put("songaaaaaaa", fresh));
        assert!(put("songccccccc", fresh));
        assert!(dir.join("songaaaaaaa.json").exists());
        assert!(dir.join("songccccccc.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn put_record_round_trips_and_reads_legacy_json_without_record() {
        let dir = temp_dir("record");
        let gate = Gate::new();
        let lyrics = vec![api::Lyrics::plain("Line one", "Source: LRCLIB".into())];
        let now = unix_now();

        assert!(put_record_in(
            &dir,
            "recsongaaaa",
            api::lyrics::Source::Lrclib,
            "42069",
            &lyrics,
            generation(),
            &gate,
        ));
        let raw = std::fs::read_to_string(dir.join("recsongaaaa.json")).unwrap();
        assert!(raw.contains(r#""record":["lrclib","42069"]"#));
        let entry = get_in(&dir, "recsongaaaa", now).unwrap();
        assert!(entry.whole);
        assert_eq!(
            entry.record,
            Some((api::lyrics::Source::Lrclib, "42069".into()))
        );
        assert_eq!(entry.lyrics, lyrics);

        // netease record keys round-trip too and stale record writes get dropped
        let before = generation();
        remove_in(&dir, "recsongbbbb", &gate, MAX_REMOVED);
        assert!(!put_record_in(
            &dir,
            "recsongbbbb",
            api::lyrics::Source::NetEase,
            "987654",
            &lyrics,
            before,
            &gate,
        ));
        assert!(!dir.join("recsongbbbb.json").exists());
        assert!(put_record_in(
            &dir,
            "recsongbbbb",
            api::lyrics::Source::NetEase,
            "987654",
            &lyrics,
            generation(),
            &gate,
        ));
        let netease = get_in(&dir, "recsongbbbb", now).unwrap();
        assert_eq!(
            netease.record,
            Some((api::lyrics::Source::NetEase, "987654".into()))
        );

        // plain puts omit the record field and old cache files lacking it load cleanly
        let plain_gen = generation();
        assert!(put_unless_removed(
            &dir,
            "plainaaaaaa",
            &lyrics,
            true,
            None,
            plain_gen,
            &gate
        ));
        let plain_raw = std::fs::read_to_string(dir.join("plainaaaaaa.json")).unwrap();
        assert!(!plain_raw.contains("record"));
        assert_eq!(get_in(&dir, "plainaaaaaa", now).unwrap().record, None);

        let legacy_json = format!(
            r#"{{"fetched_at":{now},"whole":true,"lyrics":{}}}"#,
            serde_json::to_string(&lyrics).unwrap()
        );
        std::fs::write(dir.join("legacysonga.json"), legacy_json).unwrap();
        let legacy = get_in(&dir, "legacysonga", now).unwrap();
        assert!(legacy.whole);
        assert_eq!(legacy.record, None);
        assert_eq!(legacy.lyrics, lyrics);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalidate_orders_out_of_order_writes_and_sidecar_cleanups() {
        let dir = temp_dir("invalidate");
        let gate = Gate::new();
        let first = vec![api::Lyrics::plain("First", "Source: LRCLIB".into())];
        let second = vec![api::Lyrics::plain(
            "Second",
            "Source: NetEase Cloud Music".into(),
        )];

        let gen1 = invalidate_in("racesongaaa", &gate, MAX_REMOVED);
        let gen2 = invalidate_in("racesongaaa", &gate, MAX_REMOVED);
        assert!(gen2 > gen1);

        // newer operation completes first and writes its record
        assert!(put_record_in(
            &dir,
            "racesongaaa",
            api::lyrics::Source::NetEase,
            "99",
            &second,
            gen2,
            &gate,
        ));
        // older queued operation runs late and cannot overwrite or run stale cleanup
        assert!(!put_record_in(
            &dir,
            "racesongaaa",
            api::lyrics::Source::Lrclib,
            "42",
            &first,
            gen1,
            &gate,
        ));
        let mut stale_cleanup_ran = false;
        assert!(!remove_if_current_in(
            &dir,
            "racesongaaa",
            gen1,
            &gate,
            || stale_cleanup_ran = true,
        ));
        assert!(!stale_cleanup_ran);
        let kept = get_in(&dir, "racesongaaa", unix_now()).unwrap();
        assert_eq!(
            kept.record,
            Some((api::lyrics::Source::NetEase, "99".into()))
        );
        assert_eq!(kept.lyrics, second);

        // cleanup at the current generation removes the cache file and runs its sidecar hook
        let mut current_cleanup_ran = false;
        assert!(remove_if_current_in(
            &dir,
            "racesongaaa",
            gen2,
            &gate,
            || current_cleanup_ran = true,
        ));
        assert!(current_cleanup_ran);
        assert!(!dir.join("racesongaaa.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalidate_never_blocks_on_background_io_and_serializes_writes() {
        let dir = temp_dir("nonblocking-invalidate");
        let gate = Arc::new(Gate::new());
        let id = "blocksngaaa";
        let g0 = invalidate_in(id, &gate, MAX_REMOVED);
        let stale = vec![api::Lyrics::plain("Stale", "Source: LRCLIB".into())];
        let newer = vec![api::Lyrics::plain(
            "Newer",
            "Source: NetEase Cloud Music".into(),
        )];
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let worker1_done = Arc::new(AtomicBool::new(false));

        // worker 1 holds the io lock across simulated disk I/O while UI invalidation runs
        let w1 = thread::spawn({
            let gate = Arc::clone(&gate);
            let dir = dir.clone();
            let stale = stale.clone();
            let worker1_done = Arc::clone(&worker1_done);
            move || {
                if_current_in(id, g0, &gate, || {
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    let bytes = serde_json::to_vec(&CachedLyricsRef {
                        fetched_at: unix_now(),
                        whole: true,
                        record: Some((api::lyrics::Source::Lrclib, "12")),
                        lyrics: &stale,
                    })
                    .unwrap();
                    settings::write_atomic(&dir.join(format!("{id}.json")), &bytes).unwrap();
                    worker1_done.store(true, Ordering::Release);
                })
            }
        });
        entered_rx.recv().unwrap();

        let (inv_tx, inv_rx) = mpsc::channel();
        let inv = thread::spawn({
            let gate = Arc::clone(&gate);
            move || {
                let _ = inv_tx.send(invalidate_in(id, &gate, MAX_REMOVED));
            }
        });
        let g1 = match inv_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(next_gen) => next_gen,
            Err(_) => {
                let _ = release_tx.send(());
                let _ = w1.join();
                let _ = inv.join();
                panic!("invalidate blocked while background io lock was held");
            }
        };
        inv.join().unwrap();
        assert!(g1 > g0);

        // newer worker waits for worker 1's io lock to drain, then overwrites the stale file
        let w2 = thread::spawn({
            let gate = Arc::clone(&gate);
            let dir = dir.clone();
            let newer = newer.clone();
            let worker1_done = Arc::clone(&worker1_done);
            move || {
                let ordered = if_current_in(id, g1, &gate, || worker1_done.load(Ordering::Acquire));
                let wrote = put_record_in(
                    &dir,
                    id,
                    api::lyrics::Source::NetEase,
                    "88",
                    &newer,
                    g1,
                    &gate,
                );
                (ordered, wrote)
            }
        });

        // late stale worker at g0 must skip both writes and cleanup after invalidation
        let w3 = thread::spawn({
            let gate = Arc::clone(&gate);
            let dir = dir.clone();
            move || {
                let wrote = put_record_in(
                    &dir,
                    id,
                    api::lyrics::Source::Lrclib,
                    "13",
                    &stale,
                    g0,
                    &gate,
                );
                let removed = remove_if_current_in(&dir, id, g0, &gate, || {});
                (wrote, removed)
            }
        });

        release_tx.send(()).unwrap();
        assert!(w1.join().unwrap().is_some());
        assert_eq!(w2.join().unwrap(), (Some(true), true));
        assert_eq!(w3.join().unwrap(), (false, false));

        let saved = get_in(&dir, id, unix_now()).unwrap();
        assert_eq!(
            saved.record,
            Some((api::lyrics::Source::NetEase, "88".into()))
        );
        assert_eq!(saved.lyrics, newer);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prunes_oldest_entries_past_cap_and_sweeps_tmp_files() {
        let dir = temp_dir("prune");
        let now = 1_750_000_000;
        let ids = ["aaaaaaaaaaa", "bbbbbbbbbbb", "ccccccccccc", "ddddddddddd"];
        for (i, id) in ids.iter().enumerate() {
            write_at(&dir, id, &[], now);
            let p = dir.join(format!("{id}.json"));
            let t = UNIX_EPOCH + Duration::from_secs(now + i as u64 * 10);
            let _ = std::fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(t);
        }
        std::fs::write(dir.join("stray.tmp"), b"x").unwrap();
        sweep_in(&dir, 2);
        assert!(!dir.join("stray.tmp").exists());
        assert!(!dir.join("aaaaaaaaaaa.json").exists());
        assert!(!dir.join("bbbbbbbbbbb.json").exists());
        assert!(dir.join("ccccccccccc.json").exists());
        assert!(dir.join("ddddddddddd.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gzips_large_entries() {
        let dir = temp_dir("gzip");
        let gate = Gate::new();
        let big = vec![api::Lyrics::plain(
            &"Dancing through the midnight lights\n".repeat(40),
            "Source: Better Lyrics".into(),
        )];
        let now = unix_now();
        assert!(put_unless_removed(
            &dir,
            "gzipsongaaa",
            &big,
            false,
            None,
            generation(),
            &gate
        ));
        let raw = std::fs::read(dir.join("gzipsongaaa.json")).unwrap();
        assert!(raw.starts_with(&[0x1F, 0x8B]), "payload > 512 B is gzipped");
        let loaded = get_in(&dir, "gzipsongaaa", now).unwrap();
        assert!(!loaded.whole);
        assert_eq!(loaded.lyrics, big);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
