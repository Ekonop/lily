//! AutoEq's list of headphones, kept a week, and each one's correction.

use std::{
    collections::HashMap,
    fs::File,
    future::Future,
    io::{self, BufRead, BufReader, Read},
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        LazyLock, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use url::Url;

use crate::{
    audio::eq::{BANDS, Gains},
    http::{ConditionalReply, conditional_get, github_client, github_file},
    lru::LruCache,
    motion::names::normalised,
    settings::{
        Saves, data_dir, read_etag, read_json_within, save_json, time_left, touch, write_atomic,
        write_etag,
    },
    streams::premium::unix_secs as now_secs,
};

const HOST: &str = "raw.githubusercontent.com";
/// Each model's best measurement lies under here.
const RESULTS: &str = "/jaakkopasanen/AutoEq/master/results/";
/// AutoEq adds models rarely.
const FRESH_FOR: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// A model's measured curve scarcely changes, so its correction keeps longer than the list.
const GAINS_FRESH_FOR: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// About eight times the list today.
const LIST_LIMIT: usize = 4 << 20;
/// A correction is under 500 bytes.
const PROFILE_LIMIT: usize = 16 << 10;
/// Fewer is a cut-off or wrong answer, which never replaces a good copy.
const MIN_MODELS: usize = 1_000;
/// Results a search gives, few enough to show at once.
const SHOWN: usize = 50;
/// A pause in typing before a search runs.
const SETTLE: Duration = Duration::from_millis(150);
/// In bytes, longer than a list's name could need, so a hostile list can't
/// bloat the settings.
pub const MAX_NAME: usize = 200;
/// After a failed fetch, so searches offline don't each wait on the network.
const RETRY_AFTER: Duration = Duration::from_secs(10 * 60);
/// Cached headphone corrections kept in memory and persisted on disk.
const GAINS_DISK_CAP: usize = 256;
const GAINS_DISK_MAX: u64 = 128 << 10;
/// The last failed fetch, and why.
static FAILED: Mutex<Option<(Instant, String)>> = Mutex::new(None);
/// Held through a fetch, so searches waiting share it.
static FETCHING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Packed in-memory AutoEq search index so keystroke searches scan RAM in <0.2 ms.
struct AutoEqIndex {
    blob: String,
    entries: Vec<(Range<u32>, Range<u32>, Range<u32>)>,
    stamp: Option<(SystemTime, u64)>,
}

static SEARCH_INDEX: Mutex<Option<AutoEqIndex>> = Mutex::new(None);
/// Unix epoch seconds until which the on-disk AutoEq list is known fresh.
static FRESH_UNTIL: AtomicU64 = AtomicU64::new(0);

/// Drops the transient AutoEq search index when Settings closes or hides.
pub fn trim_cache() {
    *SEARCH_INDEX.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

/// Packs `line`'s model into the index; false once offsets outgrow `u32`.
fn push_entry(
    blob: &mut String,
    entries: &mut Vec<(Range<u32>, Range<u32>, Range<u32>)>,
    line: &str,
) -> bool {
    let Some((name, model_path)) = parse_model_line(line) else {
        return true;
    };
    let norm = normalised(name);
    let Ok(n0) = u32::try_from(blob.len()) else {
        return false;
    };
    blob.push_str(name);
    let Ok(n1) = u32::try_from(blob.len()) else {
        return false;
    };
    blob.push_str(&norm);
    let Ok(r1) = u32::try_from(blob.len()) else {
        return false;
    };
    blob.push_str(model_path);
    let Ok(p1) = u32::try_from(blob.len()) else {
        return false;
    };
    entries.push((n0..n1, n1..r1, r1..p1));
    true
}

impl AutoEqIndex {
    fn from_lines<'a>(
        lines: impl Iterator<Item = &'a str>,
        stamp: Option<(SystemTime, u64)>,
    ) -> Self {
        let mut blob = String::new();
        let mut entries = Vec::new();
        for line in lines {
            if !push_entry(&mut blob, &mut entries, line) {
                break;
            }
        }
        blob.shrink_to_fit();
        entries.shrink_to_fit();
        Self {
            blob,
            entries,
            stamp,
        }
    }

    fn from_file(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let meta = file.metadata()?;
        let len = meta.len();
        if len > LIST_LIMIT as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "AutoEq's list is too large",
            ));
        }
        let stamp = meta.modified().ok().map(|m| (m, len));
        let mut reader = BufReader::new(file.take(LIST_LIMIT as u64 + 1));
        let mut blob = String::with_capacity((len as usize).min(LIST_LIMIT));
        let mut entries = Vec::with_capacity(6000);
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 || !push_entry(&mut blob, &mut entries, &line) {
                break;
            }
        }
        if reader.get_ref().limit() == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "AutoEq's list is too large",
            ));
        }
        blob.shrink_to_fit();
        entries.shrink_to_fit();
        Ok(Self {
            blob,
            entries,
            stamp,
        })
    }

    fn search(&self, query: &str) -> Vec<Model> {
        let mut out = Vec::new();
        for (name_r, norm_r, path_r) in &self.entries {
            if self.blob[norm_r.start as usize..norm_r.end as usize].contains(query) {
                out.push(Model {
                    name: self.blob[name_r.start as usize..name_r.end as usize].to_owned(),
                    path: self.blob[path_r.start as usize..path_r.end as usize].to_owned(),
                });
                if out.len() >= SHOWN {
                    break;
                }
            }
        }
        out
    }
}

type GainsResult = Result<Gains, String>;

struct GainsState {
    /// Each correction with the Unix second it was fetched.
    cache: LruCache<String, (Gains, u64)>,
    inflight: HashMap<String, (u64, watch::Receiver<Option<GainsResult>>)>,
    disk_path: Option<PathBuf>,
    disk_loaded: bool,
}

/// One saved without a fetch time reads it as 0, so stale but still usable.
#[derive(Serialize, Deserialize)]
struct StoredGains(String, Gains, #[serde(default)] u64);

/// Measured curves rarely change; a time ahead of the clock says nothing, so is stale.
fn gains_fresh(fetched: u64, now: u64) -> bool {
    (fetched..fetched.saturating_add(GAINS_FRESH_FOR.as_secs())).contains(&now)
}

fn gains_cache_path() -> PathBuf {
    data_dir().join("autoeq-gains.json")
}

fn load_gains_disk(path: &Path) -> Vec<StoredGains> {
    let Some(entries) = read_json_within::<Vec<StoredGains>>(path, GAINS_DISK_MAX) else {
        return Vec::new();
    };
    entries
        .into_iter()
        .filter(|StoredGains(k, g, _)| {
            !k.is_empty() && k.len() <= 512 && g.iter().all(|v| v.is_finite())
        })
        .collect()
}

/// In ticket order, so a late snapshot never overwrites a newer one.
fn save_gains_disk(saves: &Saves, ticket: u64, path: &Path, entries: &[StoredGains]) -> bool {
    saves.save_with(ticket, || {
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
            && let Err(e) = std::fs::create_dir_all(dir)
        {
            log::warn!("could not save AutoEq gains cache: {e}");
            return false;
        }
        save_json(path, &entries, "AutoEq gains cache")
    })
}

static GAINS_STATE: LazyLock<Mutex<GainsState>> = LazyLock::new(|| {
    Mutex::new(GainsState {
        cache: LruCache::new(GAINS_DISK_CAP),
        inflight: HashMap::new(),
        disk_path: Some(gains_cache_path()),
        disk_loaded: false,
    })
});
static NEXT_INFLIGHT_ID: AtomicU64 = AtomicU64::new(1);
static GAINS_SAVES: Saves = Saves::new();

struct InFlightGuard<'a> {
    state: &'a Mutex<GainsState>,
    key: Option<String>,
    id: u64,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state
                .inflight
                .get(&key)
                .is_some_and(|(id, _)| *id == self.id)
            {
                state.inflight.remove(&key);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Model {
    pub name: String,
    /// Under `RESULTS`, percent-encoded as the list has it.
    path: String,
}

fn path() -> PathBuf {
    data_dir().join("autoeq.md")
}

/// Models whose names hold `query`, ignoring case, accents, spaces and
/// symbols. Waits for typing to settle, so the next key's abort costs nothing.
pub async fn search(query: String) -> Result<Vec<Model>, String> {
    let query = normalised(&query);
    if query.is_empty() {
        return Ok(Vec::new());
    }
    tokio::time::sleep(SETTLE).await;
    if now_secs() < FRESH_UNTIL.load(Ordering::Relaxed) {
        let guard = SEARCH_INDEX.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(index) = guard.as_ref() {
            return Ok(index.search(&query));
        }
    }
    // Its own task, so the next key's abort leaves a fetch running.
    let refreshed = tokio::spawn(refresh()).await.map_err(|e| e.to_string())?;
    let search = move || match refreshed {
        Ok(Some(list)) => {
            let path = path();
            let stamp = std::fs::metadata(&path)
                .ok()
                .and_then(|m| m.modified().ok().map(|modified| (modified, m.len())));
            let index = AutoEqIndex::from_lines(list.lines(), stamp);
            let out = index.search(&query);
            *SEARCH_INDEX.lock().unwrap_or_else(PoisonError::into_inner) = Some(index);
            Ok(out)
        }
        Ok(None) => search_cached_file(&path(), &query).map_err(|e| e.to_string()),
        Err(e) => search_cached_file(&path(), &query).map_err(|_| e),
    };
    (tokio::task::spawn_blocking(search).await).map_err(|e| e.to_string())?
}

fn search_cached_file(path: &Path, query: &str) -> io::Result<Vec<Model>> {
    let meta = std::fs::metadata(path)?;
    let stamp = meta.modified().ok().map(|m| (m, meta.len()));
    {
        let guard = SEARCH_INDEX.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(index) = guard.as_ref()
            && stamp.is_some()
            && index.stamp == stamp
        {
            return Ok(index.search(query));
        }
    }
    let index = AutoEqIndex::from_file(path)?;
    let out = index.search(query);
    *SEARCH_INDEX.lock().unwrap_or_else(PoisonError::into_inner) = Some(index);
    Ok(out)
}

/// A fresh list, once the copy kept is a week old or missing; a stale copy
/// serves a while after a failure.
async fn refresh() -> Result<Option<String>, String> {
    let _fetching = FETCHING.lock().await;
    let failed = FAILED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    // Searches queued behind a failed fetch, or soon after, share its error.
    if let Some((at, e)) = failed
        && at.elapsed() < RETRY_AFTER
    {
        return Err(e);
    }
    if now_secs() < FRESH_UNTIL.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let (left, has_file, etag) = tokio::task::spawn_blocking(|| {
        let path = path();
        let has_file = std::fs::metadata(&path).is_ok_and(|m| m.len() > 0);
        let left = time_left(&path, FRESH_FOR);
        let etag = has_file.then(|| read_etag(&path)).flatten();
        (left, has_file, etag)
    })
    .await
    .unwrap_or((Duration::ZERO, false, None));
    if !left.is_zero() {
        FRESH_UNTIL.store(
            now_secs().saturating_add(left.as_secs().max(1)),
            Ordering::Relaxed,
        );
        return Ok(None);
    }
    if has_file && crate::platform::network::metered() {
        return Ok(None);
    }
    let reply = fetch_list_conditional(etag.as_deref())
        .await
        .inspect_err(|e| {
            *FAILED.lock().unwrap_or_else(PoisonError::into_inner) =
                Some((Instant::now(), e.clone()));
        })?;
    let saved = tokio::task::spawn_blocking(move || apply_list_reply(&path(), reply))
        .await
        .map_err(|e| e.to_string())?;
    saved
        .inspect(|_| {
            FRESH_UNTIL.store(
                now_secs().saturating_add(FRESH_FOR.as_secs()),
                Ordering::Relaxed,
            );
        })
        .inspect_err(|e| {
            *FAILED.lock().unwrap_or_else(PoisonError::into_inner) =
                Some((Instant::now(), e.clone()));
        })
}

async fn fetch_list_conditional(etag: Option<&str>) -> Result<ConditionalReply, String> {
    let target = url(&format!("{RESULTS}README.md")).ok_or("AutoEq's address was refused")?;
    conditional_get(github_client().get(target), etag, LIST_LIMIT)
        .await
        .map_err(|e| e.to_string())
}

fn apply_list_reply(path: &Path, reply: ConditionalReply) -> Result<Option<String>, String> {
    match reply {
        ConditionalReply::NotModified { etag } => {
            if !touch(path) {
                write_etag(path, None);
                return Err("AutoEq returned 304 without a cached list".to_owned());
            }
            if let Some(tag) = etag {
                write_etag(path, Some(&tag));
            }
            Ok(None)
        }
        ConditionalReply::Modified { bytes, etag } => {
            // Reject empty or cut-off lists before replacing the copy on disk.
            let list = String::from_utf8(bytes)
                .ok()
                .filter(|list| list.lines().filter_map(parse_model_line).count() >= MIN_MODELS)
                .ok_or_else(|| "it didn't read".to_owned())?;
            match write_atomic(path, list.as_bytes()) {
                Ok(()) => write_etag(path, etag.as_deref()),
                Err(e) => log::warn!("could not save AutoEq's list: {e}"),
            }
            Ok(Some(list))
        }
    }
}

/// The model's correction: a gain in dB for each band, cached in an LRU and
/// coalesced across concurrent requests for the same model.
pub async fn gains(model: &Model) -> Result<Gains, String> {
    let target = url(&fixed_band_path(model)).ok_or("AutoEq's address was refused")?;
    let metered = crate::platform::network::metered();
    gains_with(&GAINS_STATE, model.path.clone(), metered, || {
        let target = target.clone();
        async move {
            let text = github_file(target, PROFILE_LIMIT).await?;
            std::str::from_utf8(&text)
                .ok()
                .and_then(fixed_band)
                .ok_or_else(|| "it didn't read".to_owned())
        }
    })
    .await
}

async fn gains_with<F, Fut>(
    state: &Mutex<GainsState>,
    key: String,
    metered: bool,
    mut fetch: F,
) -> GainsResult
where
    F: FnMut() -> Fut,
    Fut: Future<Output = GainsResult>,
{
    let load_path = {
        let guard = state.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.disk_loaded {
            None
        } else {
            guard.disk_path.clone()
        }
    };
    if let Some(path) = load_path {
        let entries = tokio::task::spawn_blocking(move || load_gains_disk(&path))
            .await
            .unwrap_or_default();
        let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
        if !guard.disk_loaded {
            for StoredGains(k, g, at) in entries {
                if guard.cache.peek(&k).is_none() {
                    guard.cache.set(k, (g, at));
                }
            }
            guard.disk_loaded = true;
        }
    }
    loop {
        let wait_or_lead = {
            let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
            let cached = guard.cache.get(&key).copied();
            if let Some((gains, at)) = cached
                && (gains_fresh(at, now_secs()) || metered)
            {
                return Ok(gains);
            }
            if let Some((_, rx)) = guard.inflight.get(&key) {
                Err(rx.clone())
            } else {
                let id = NEXT_INFLIGHT_ID.fetch_add(1, Ordering::Relaxed);
                let (tx, rx) = watch::channel(None);
                guard.inflight.insert(key.clone(), (id, rx));
                Ok((id, tx, cached.map(|(gains, _)| gains)))
            }
        };
        match wait_or_lead {
            Err(mut rx) => {
                // If the leader was cancelled before replying, loop and take over.
                if let Ok(found) = rx.wait_for(|v| v.is_some()).await
                    && let Some(result) = found.as_ref()
                {
                    return result.clone();
                }
            }
            Ok((id, tx, stale)) => {
                let mut cleanup = InFlightGuard {
                    state,
                    key: Some(key.clone()),
                    id,
                };
                let fetched = fetch().await;
                let persist = {
                    let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
                    if guard.inflight.get(&key).is_some_and(|(cur, _)| *cur == id) {
                        guard.inflight.remove(&key);
                    }
                    if let Ok(gains) = fetched {
                        guard.cache.set(key.clone(), (gains, now_secs()));
                        guard.disk_path.as_ref().map(|p| {
                            let snapshot: Vec<StoredGains> = guard
                                .cache
                                .iter()
                                .map(|(k, &(g, at))| StoredGains(k.clone(), g, at))
                                .collect();
                            (GAINS_SAVES.ticket(), p.clone(), snapshot)
                        })
                    } else {
                        None
                    }
                };
                // A stale correction still serves when its refetch fails, as offline.
                let result = fetched.or_else(|e| stale.ok_or(e));
                cleanup.key = None;
                let _ = tx.send(Some(result.clone()));
                if let Some((ticket, path, snapshot)) = persist {
                    let save = move || save_gains_disk(&GAINS_SAVES, ticket, &path, &snapshot);
                    let _ = tokio::task::spawn_blocking(save).await;
                }
                return result;
            }
        }
    }
}

fn fixed_band_path(model: &Model) -> String {
    let folder = model.path.rsplit('/').next().unwrap_or_default();
    format!("{RESULTS}{}/{folder}%20FixedBandEQ.txt", model.path)
}

/// `path` on AutoEq's host, or none should the URL not keep it exactly, as
/// a path from the list could otherwise reach elsewhere.
fn url(path: &str) -> Option<Url> {
    let url = Url::parse(&format!("https://{HOST}{path}")).ok()?;
    (url.host_str() == Some(HOST) && url.path() == path && url.query().is_none()).then_some(url)
}

// Case-insensitive check for `%2e`, `%2f`, or `%5c` without allocating a lowercased copy.
fn has_encoded_escape(path: &str) -> bool {
    let bytes = path.as_bytes();
    for i in 0..bytes.len().saturating_sub(2) {
        if bytes[i] == b'%' {
            let hi = bytes[i + 1].to_ascii_lowercase();
            let lo = bytes[i + 2].to_ascii_lowercase();
            if matches!((hi, lo), (b'2', b'e' | b'f') | (b'5', b'c')) {
                return true;
            }
        }
    }
    false
}

// Validates a `- [Name](./source/rig/Name)` line in place with zero allocations.
fn parse_model_line(line: &str) -> Option<(&str, &str)> {
    let line = line.trim_end_matches(['\r', '\n']);
    let (name, path) = line.strip_prefix("- [")?.split_once("](./")?;
    let path = path.strip_suffix(')')?;
    if name.is_empty() || name.len() > MAX_NAME {
        return None;
    }
    let mut parts = path.split('/');
    let (Some(a), Some(b), Some(c), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    let bad = |p: &str| p.is_empty() || p == "." || p == "..";
    let sound = !bad(a)
        && !bad(b)
        && !bad(c)
        && !path.contains([' ', '?', '#', '\\'])
        && !has_encoded_escape(path);
    sound.then_some((name, path))
}

#[cfg(test)]
fn models(list: &str) -> impl Iterator<Item = Model> {
    list.lines()
        .filter_map(parse_model_line)
        .map(|(name, path)| Model {
            name: name.to_owned(),
            path: path.to_owned(),
        })
}

/// The equaliser's ten bands, in order, from AutoEq's fixed-band file; its
/// preamp is left to the equaliser's own.
fn fixed_band(text: &str) -> Option<Gains> {
    let mut gains = Gains::default();
    let mut bands = 0;
    for line in text.lines().filter(|l| l.starts_with("Filter")) {
        let words: Vec<&str> = line.split_whitespace().collect();
        let &[_, _, "ON", "PK", "Fc", hz, "Hz", "Gain", db, "dB", "Q", q] = words.as_slice() else {
            return None;
        };
        let hz: f64 = hz.parse().ok()?;
        let db: f32 = db.parse().ok().filter(|db: &f32| db.is_finite())?;
        let q: f64 = q.parse().ok()?;
        if *BANDS.get(bands)? != hz || (q - std::f64::consts::SQRT_2).abs() > 0.01 {
            return None;
        }
        gains[bands] = db;
        bands += 1;
    }
    (bands == BANDS.len()).then_some(gains)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Cut from `results/README.md`, with hostile lines added.
    const LIST: &str = "# Recommended Results
[Headphone Ranking](./RANKING.md).

- [1MORE Aero (ANC Off)](./HypetheSonics/GRAS%20RA0045%20in-ear/1MORE%20Aero%20(ANC%20Off))
- [Sennheiser HD 650](./oratory1990/over-ear/Sennheiser%20HD%20650)
- [Gaudio Tödi](./ToneDeafMonk/in-ear/Gaudio%20T%C3%B6di)
- [Broken](./has space/Broken)
- [Elsewhere](./crinacle/%2E%2E/%2E%2E)
- [Up](./crinacle/../x)
- [Deeper](./crinacle/in-ear%2Fmore/Deeper)
- [Asking](./crinacle/in-ear/Asking?x=1)
- [Marked](./crinacle/in-ear/Marked#top)
- [Short](./crinacle/Short)
";

    /// Sennheiser HD 650's, by oratory1990.
    const FIXED_BAND: &str = "Preamp: -7.4 dB
Filter 1: ON PK Fc 31 Hz Gain 7.0 dB Q 1.41
Filter 2: ON PK Fc 62 Hz Gain 2.6 dB Q 1.41
Filter 3: ON PK Fc 125 Hz Gain -1.2 dB Q 1.41
Filter 4: ON PK Fc 250 Hz Gain -2.2 dB Q 1.41
Filter 5: ON PK Fc 500 Hz Gain 0.5 dB Q 1.41
Filter 6: ON PK Fc 1000 Hz Gain -1.0 dB Q 1.41
Filter 7: ON PK Fc 2000 Hz Gain 0.7 dB Q 1.41
Filter 8: ON PK Fc 4000 Hz Gain -1.2 dB Q 1.41
Filter 9: ON PK Fc 8000 Hz Gain 5.1 dB Q 1.41
Filter 10: ON PK Fc 16000 Hz Gain -3.6 dB Q 1.41
";

    #[test]
    fn reads_the_models_and_their_paths() {
        let models: Vec<Model> = models(LIST).collect();
        let names: Vec<&str> = models.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(
            names,
            ["1MORE Aero (ANC Off)", "Sennheiser HD 650", "Gaudio Tödi"]
        );
        assert_eq!(
            models[0].path, "HypetheSonics/GRAS%20RA0045%20in-ear/1MORE%20Aero%20(ANC%20Off)",
            "its own brackets kept"
        );
    }

    #[test]
    fn searches_whatever_the_case_accents_and_spaces() {
        let index = AutoEqIndex::from_lines(LIST.lines(), None);
        let names = |query: &str| -> Vec<String> {
            index
                .search(&normalised(query))
                .into_iter()
                .map(|m| m.name)
                .collect()
        };
        assert_eq!(names("hd650"), ["Sennheiser HD 650"]);
        assert_eq!(names("TODI"), ["Gaudio Tödi"]);
        assert!(names("nothing like it").is_empty());

        // The copy on disk searches the same.
        let dir = std::env::temp_dir().join(format!("lily-autoeq-s-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("autoeq.md");
        std::fs::write(&path, LIST).unwrap();
        assert_eq!(
            search_cached_file(&path, &normalised("hd650")).unwrap(),
            index.search(&normalised("hd650"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_the_ten_bands_leaving_the_preamp() {
        assert_eq!(
            fixed_band(FIXED_BAND),
            Some([7.0, 2.6, -1.2, -2.2, 0.5, -1.0, 0.7, -1.2, 5.1, -3.6])
        );
        let elsewhere = FIXED_BAND.replace("Fc 62 Hz", "Fc 64 Hz");
        let narrower = FIXED_BAND.replace("Q 1.41\nFilter 2", "Q 2.00\nFilter 2");
        let short = FIXED_BAND.replace("Filter 10: ON PK Fc 16000 Hz Gain -3.6 dB Q 1.41\n", "");
        let unsound = FIXED_BAND.replace("Gain 7.0", "Gain NaN");
        let off = FIXED_BAND.replace("Filter 3: ON", "Filter 3: OFF");
        for text in [elsewhere, narrower, short, unsound, off] {
            assert_eq!(fixed_band(&text), None, "never mapped loosely: {text}");
        }
    }

    #[tokio::test]
    async fn a_failed_fetch_is_not_tried_again_soon() {
        *FAILED.lock().unwrap() = Some((Instant::now(), "offline".into()));
        assert_eq!(refresh().await, Err("offline".to_owned()));
        *FAILED.lock().unwrap() = None;
    }

    #[tokio::test]
    async fn never_fetches_outside_the_results() {
        let model = Model {
            name: "Out".into(),
            path: "../../../x".into(),
        };
        assert_eq!(
            gains(&model).await,
            Err("AutoEq's address was refused".to_owned())
        );
    }

    #[test]
    fn conditional_list_reply_handles_304_and_validates_200() {
        let dir = std::env::temp_dir().join(format!("lily-autoeq-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("autoeq.md");

        let valid: String = (0..MIN_MODELS)
            .map(|i| format!("- [Model {i}](./src/rig/Model%20{i})\n"))
            .collect();

        // 200 writes the validated list and saves its ETag sidecar.
        let saved = apply_list_reply(
            &path,
            ConditionalReply::Modified {
                bytes: valid.clone().into_bytes(),
                etag: Some("\"e1\"".into()),
            },
        )
        .unwrap();
        assert_eq!(saved.as_deref(), Some(valid.as_str()));
        assert_eq!(read_etag(&path).as_deref(), Some("\"e1\""));

        // Empty or cut-off 200 is rejected without disturbing disk or ETag.
        assert!(
            apply_list_reply(
                &path,
                ConditionalReply::Modified {
                    bytes: Vec::new(),
                    etag: Some("\"bad\"".into()),
                },
            )
            .is_err()
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), valid);
        assert_eq!(read_etag(&path).as_deref(), Some("\"e1\""));

        // 304 touches mtime and updates the ETag when provided.
        let old = std::time::UNIX_EPOCH + Duration::from_secs(1_000);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert_eq!(
            apply_list_reply(
                &path,
                ConditionalReply::NotModified {
                    etag: Some("\"e2\"".into()),
                },
            )
            .unwrap(),
            None
        );
        assert!(std::fs::metadata(&path).unwrap().modified().unwrap() > old);
        assert_eq!(read_etag(&path).as_deref(), Some("\"e2\""));

        // 200 without an ETag clears any stale sidecar.
        assert!(
            apply_list_reply(
                &path,
                ConditionalReply::Modified {
                    bytes: valid.into_bytes(),
                    etag: None,
                },
            )
            .unwrap()
            .is_some()
        );
        assert_eq!(read_etag(&path), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn gains_lru_caches_up_to_its_cap_and_coalesces() {
        use std::sync::{Arc, atomic::AtomicUsize};
        use tokio::sync::Notify;

        let state = Arc::new(Mutex::new(GainsState {
            cache: LruCache::new(GAINS_DISK_CAP),
            inflight: HashMap::new(),
            disk_path: None,
            disk_loaded: true,
        }));
        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let g0: Gains = [1.0; 10];

        let s1 = Arc::clone(&state);
        let c1 = Arc::clone(&calls);
        let st1 = Arc::clone(&started);
        let r1 = Arc::clone(&release);
        let t1 = tokio::spawn(async move {
            gains_with(&s1, "m0".into(), false, || {
                let c = Arc::clone(&c1);
                let st = Arc::clone(&st1);
                let r = Arc::clone(&r1);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    st.notify_one();
                    r.notified().await;
                    Ok(g0)
                }
            })
            .await
        });

        started.notified().await;
        let s2 = Arc::clone(&state);
        let c2 = Arc::clone(&calls);
        let t2 = tokio::spawn(async move {
            gains_with(&s2, "m0".into(), false, || {
                let c = Arc::clone(&c2);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    Ok([9.0; 10])
                }
            })
            .await
        });
        tokio::task::yield_now().await;
        release.notify_one();

        assert_eq!(t1.await.unwrap(), Ok(g0));
        assert_eq!(t2.await.unwrap(), Ok(g0));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "concurrent fetches share one request"
        );

        // Cache hit costs zero fetches.
        let hit = gains_with(&state, "m0".into(), false, || {
            let c = Arc::clone(&calls);
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                Ok([2.0; 10])
            }
        })
        .await;
        assert_eq!(hit, Ok(g0));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Fill the remaining slots, promote m0, then insert one more to evict m1.
        for i in 1..GAINS_DISK_CAP {
            let g = [i as f32; 10];
            assert_eq!(
                gains_with(&state, format!("m{i}"), false, || async move { Ok(g) }).await,
                Ok(g)
            );
        }
        let _ = gains_with(&state, "m0".into(), false, || async {
            Err("should hit".into())
        })
        .await;
        let next = format!("m{GAINS_DISK_CAP}");
        assert_eq!(
            gains_with(&state, next, false, || async { Ok([64.0; 10]) }).await,
            Ok([64.0; 10])
        );
        // m0 stayed hot; m1 was the oldest and got evicted.
        assert_eq!(
            gains_with(&state, "m0".into(), false, || async {
                Err("should stay cached".into())
            })
            .await,
            Ok(g0)
        );
        let refetched = gains_with(&state, "m1".into(), false, || {
            let c = Arc::clone(&calls);
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                Ok([11.0; 10])
            }
        })
        .await;
        assert_eq!(refetched, Ok([11.0; 10]));
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Errors are never cached.
        assert!(
            gains_with(&state, "fail".into(), false, || async {
                Err("boom".into())
            })
            .await
            .is_err()
        );
        assert_eq!(
            gains_with(&state, "fail".into(), false, || async { Ok([3.0; 10]) }).await,
            Ok([3.0; 10])
        );
    }

    #[tokio::test]
    async fn a_stale_correction_is_refetched_yet_serves_when_that_fails() {
        let now = now_secs();
        let ttl = GAINS_FRESH_FOR.as_secs();
        assert!(gains_fresh(now - ttl + 1, now) && !gains_fresh(now - ttl, now));
        assert!(!gains_fresh(0, now), "saved before fetch times");
        assert!(!gains_fresh(now + 60, now), "ahead of the clock");

        let state = Mutex::new(GainsState {
            cache: LruCache::new(GAINS_DISK_CAP),
            inflight: HashMap::new(),
            disk_path: None,
            disk_loaded: true,
        });
        {
            let mut guard = state.lock().unwrap();
            guard.cache.set("fresh".into(), ([1.0; 10], now));
            guard.cache.set("old".into(), ([2.0; 10], 0));
            guard.cache.set("stale".into(), ([3.0; 10], now - ttl));
        }
        let offline = || async { Err("offline".to_owned()) };
        let newer = || async { Ok([9.0; 10]) };
        assert_eq!(
            gains_with(&state, "fresh".into(), false, newer).await,
            Ok([1.0; 10])
        );
        // A metered connection serves a stale correction rather than refetching.
        assert_eq!(
            gains_with(&state, "stale".into(), true, || async {
                panic!("metered stale correction must not refetch")
            })
            .await,
            Ok([3.0; 10])
        );
        assert_eq!(
            gains_with(&state, "old".into(), false, offline).await,
            Ok([2.0; 10])
        );
        assert_eq!(
            gains_with(&state, "stale".into(), false, newer).await,
            Ok([9.0; 10])
        );
        let refetched = state.lock().unwrap().cache.peek("stale").copied();
        assert!(refetched.is_some_and(|(_, at)| gains_fresh(at, now_secs())));
    }

    #[test]
    fn a_late_gains_save_never_overwrites_a_newer() {
        let dir = std::env::temp_dir().join(format!("lily-autoeq-g-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("autoeq-gains.json");
        let saves = Saves::new();
        let (older, newer) = (saves.ticket(), saves.ticket());
        let entry = |k: &str| vec![StoredGains(k.into(), [1.0; 10], 1)];
        assert!(save_gains_disk(&saves, newer, &path, &entry("b")));
        assert!(save_gains_disk(&saves, older, &path, &entry("a")));
        let kept: Vec<String> = load_gains_disk(&path).into_iter().map(|s| s.0).collect();
        assert_eq!(kept, ["b"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `cargo test --locked live_autoeq_still_reads -- --ignored`
    #[tokio::test]
    #[ignore = "fetches AutoEq's list and a correction from GitHub"]
    async fn live_autoeq_still_reads() {
        let ConditionalReply::Modified { bytes, .. } = fetch_list_conditional(None).await.unwrap()
        else {
            panic!("unexpected 304 without an ETag");
        };
        let list = String::from_utf8(bytes).unwrap();
        let listed = list.lines().filter(|l| l.starts_with("- [")).count();
        let models: Vec<Model> = models(&list).collect();
        assert_eq!(models.len(), listed, "every model's path reads");
        let refused: Vec<&Model> = (models.iter())
            .filter(|m| url(&fixed_band_path(m)).is_none())
            .collect();
        assert!(refused.is_empty(), "{refused:?}");
        let index = AutoEqIndex::from_lines(list.lines(), None);
        let model = index.search(&normalised("Sennheiser HD 650")).remove(0);
        assert!(gains(&model).await.is_ok(), "{model:?}");
    }
}
