//! Downloads a stream into memory in the background and serves it to the
//! demuxer as a seekable file, blocking reads until their bytes arrive. The
//! download follows the reader, so a seek ahead is fetched next and the gaps
//! after. A file on disk is served in place, and a stream to be kept is
//! written out once whole.

mod blocks;
mod download;

use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    ops::{Deref, DerefMut},
    os::windows::fs::FileExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, Weak,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use blocks::State;
pub use download::FetchFileError;
use symphonia::core::io::MediaSource;

use super::Keep;

/// googlevideo throttles large single requests, so the file is fetched in
/// ranges no bigger than this, each within one aligned block.
const CHUNK: u64 = 1024 * 1024;
/// Downloads to disk want the whole file, so they take fewer, larger ranges,
/// still well under the size googlevideo throttles.
pub(super) const FILE_CHUNK: u64 = 4 * CHUNK;
#[cfg(test)]
const HEAD_LEN: u64 = crate::streams::HEAD_LEN as u64;
const INITIAL_RANGE_LEN: u64 = 256 * 1024;
const SECOND_RANGE_LEN: u64 = 512 * 1024;
const START_THRESHOLD: u64 = 256 * 1024;
const PLAY_CUSHION: u64 = 1_536 * 1024;
// Refills quantise to 4 MiB multiples past the low-water mark so radio wakes stay infrequent.
const REFILL_LEN: u64 = 4 * CHUNK;
const PAUSE_CUSHION: u64 = 256 * 1024;
// Queue only as much as a fresh start. Decoding a long Automix intro can
// still ask for the next range through the demand floor.
const UPCOMING_LIMIT: u64 = SECOND_RANGE_LEN;
// Non-kept streams over 4 MiB use a sliding window; kept streams allow up to 64 MiB before handoff.
const WINDOW_FROM: u64 = 4 * CHUNK;
const KEPT_WINDOW_FROM: u64 = 64 * CHUNK;

// Keep 1 MiB behind and 3 MiB ahead when windowing to bound RAM to ~4 MiB.
const KEEP_BEHIND: usize = 1;
const KEEP_AHEAD: usize = 3;

/// Adaptive pacing state kept alongside `blocks::State` under the same mutex.
#[derive(Default)]
struct Pacing {
    paced: bool,
    paused: bool,
    upcoming_cap: Option<u64>,
    /// Demand floor raised before blocking reads so probes and seeks never stall.
    needed_byte: u64,
}

#[derive(Default)]
struct DownloadState {
    inner: State,
    pacing: Pacing,
    /// Long kept streams (> `WINDOW_FROM`) spill completed blocks behind `pos` to a temp file.
    can_spill: bool,
    /// Delete-on-close temporary file backing spilled blocks until final cache handoff or cancel.
    spill: Option<Arc<File>>,
}

impl Deref for DownloadState {
    type Target = State;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for DownloadState {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

impl DownloadState {
    pub(super) fn next_range(&self) -> Option<u64> {
        self.inner.next_range()
    }

    pub(super) fn allowed_end(&self) -> u64 {
        if !self.pacing.paced {
            return u64::MAX;
        }
        if let Some(cap) = self.pacing.upcoming_cap {
            let base = if self.pacing.paused {
                PAUSE_CUSHION.min(cap)
            } else {
                cap
            };
            return base.max(self.pacing.needed_byte);
        }
        let base = self.inner.pos;
        let allowed = if self.pacing.paused {
            if base < INITIAL_RANGE_LEN {
                PAUSE_CUSHION
            } else {
                base.saturating_add(PAUSE_CUSHION)
            }
        } else if base < START_THRESHOLD {
            SECOND_RANGE_LEN
        } else {
            refill_end(base.saturating_add(PLAY_CUSHION), self.inner.total)
        };
        allowed.max(self.pacing.needed_byte)
    }

    /// Next complete block behind `pos` ready to spill to the temporary file and leave RAM.
    pub(super) fn next_spillable(&self) -> Option<u64> {
        if !self.can_spill
            || self.inner.window
            || self.inner.cancelled
            || self.inner.done
            || self.inner.total == 0
            || self.inner.spilling.is_some()
        {
            return None;
        }
        let from = self.inner.pos / CHUNK;
        self.inner
            .blocks
            .range(..from)
            .find(|&(&b, bytes)| {
                !self.inner.is_spilled(b)
                    && !bytes.is_empty()
                    && bytes.len() == self.inner.block_size(b)
            })
            .map(|(&b, _)| b)
    }

    pub(super) fn should_wait(&self, start: u64) -> bool {
        if !self.pacing.paced {
            return false;
        }
        if self.pacing.paused && start < (self.inner.pos / CHUNK) * CHUNK {
            return true;
        }
        start >= self.allowed_end()
    }

    /// Updates the reader position and reports whether the download thread should wake.
    fn advance_pos(&mut self, pos: u64) -> bool {
        if self.inner.done || self.inner.pos == pos {
            self.inner.pos = pos;
            if pos >= self.pacing.needed_byte {
                self.pacing.needed_byte = 0;
            }
            return false;
        }
        let prev_block = self.inner.pos / CHUNK;
        let was_ready = self.next_range().is_some_and(|off| !self.should_wait(off));
        self.inner.pos = pos;
        if pos >= self.pacing.needed_byte {
            self.pacing.needed_byte = 0;
        }
        self.inner.pos / CHUNK != prev_block
            || (!was_ready && self.next_range().is_some_and(|off| !self.should_wait(off)))
    }
}

// Next 4 MiB multiple past `ahead`, merging any trailing remainder smaller than one refill.
fn refill_end(ahead: u64, total: u64) -> u64 {
    let end = (ahead / REFILL_LEN + 1).saturating_mul(REFILL_LEN);
    if total > 0 && end.saturating_add(REFILL_LEN) > total {
        total
    } else {
        end
    }
}

// Exclusive end of one HTTP range starting at `start`: cold-starts 0..512 KiB when unpaused,
// caps at 256 KiB when paused, and aligns to 1 MiB blocks thereafter without u64 overflow.
pub(super) fn range_end(start: u64, total: u64, paced: bool, allowed: u64) -> u64 {
    if total == 0 {
        return u64::MAX;
    }
    if start >= total {
        return total;
    }
    if paced && start < CHUNK {
        let boundary = if start < INITIAL_RANGE_LEN {
            if allowed >= SECOND_RANGE_LEN {
                SECOND_RANGE_LEN
            } else {
                INITIAL_RANGE_LEN
            }
        } else if start < SECOND_RANGE_LEN {
            SECOND_RANGE_LEN
        } else {
            CHUNK
        };
        return boundary.min(total);
    }
    start.saturating_add((total - start).min(CHUNK - start % CHUNK))
}

/// Account and quality scope isolating shared live stream transfers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TransferScope {
    pub account_epoch: u64,
    pub signed_in: bool,
    pub quality: crate::settings::Quality,
}

/// Per-encode identity for sharing live transfers between playback and downloads.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TransferKey {
    pub video_id: String,
    pub itag: u32,
}

#[derive(Default)]
struct TransferPrefix {
    source: Option<Weak<Download>>,
    end: u64,
    // The owner whose cold-start request is in flight.
    opening: Option<u64>,
}

/// Shared live transfer state so concurrent playback and downloads reuse prefix bytes and redirects.
pub struct LiveTransfer {
    url: String,
    headers: Vec<(String, String)>,
    size: u64,
    redirected_url: Mutex<Option<String>>,
    prefix: Mutex<TransferPrefix>,
    changed: Condvar,
}

impl LiveTransfer {
    fn new(url: String, headers: Vec<(String, String)>, size: u64) -> Self {
        Self {
            url,
            headers,
            size,
            redirected_url: Mutex::new(None),
            prefix: Mutex::new(TransferPrefix::default()),
            changed: Condvar::new(),
        }
    }

    pub fn matches(&self, url: &str, headers: &[(String, String)], size: u64) -> bool {
        self.size == size && self.headers == headers && download::same_file(&self.url, url)
    }

    pub fn record_redirect(&self, url: String) {
        let mut slot = self
            .redirected_url
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if slot.is_none() {
            *slot = Some(url);
        }
    }

    pub fn redirected_url(&self) -> Option<String> {
        self.redirected_url
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn publish_download(&self, dl: &Arc<Download>, end: u64) {
        let mut prefix = self.prefix.lock().unwrap_or_else(PoisonError::into_inner);
        if end > prefix.end {
            prefix.source = Some(Arc::downgrade(dl));
            prefix.end = end;
            drop(prefix);
            self.changed.notify_all();
        }
    }

    // Lets a second cold start follow the first's in-flight request; with `claim`, an owner
    // that will publish takes the opening when free.
    pub(super) fn wait_for_start(
        &self,
        owner: u64,
        start: u64,
        deadline: Instant,
        claim: bool,
        cancel: &crate::streams::sabr::Cancel,
    ) -> bool {
        let mut prefix = self.prefix.lock().unwrap_or_else(PoisonError::into_inner);
        if start != prefix.end {
            return false;
        }
        let Some(other) = prefix.opening else {
            if claim {
                prefix.opening = Some(owner);
            }
            return false;
        };
        if other == owner {
            return false;
        }
        let mut waited = false;
        while !cancel.is_cancelled() && prefix.end == start && prefix.opening.is_some() {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            waited = true;
            let (guard, timeout) = self
                .changed
                .wait_timeout(prefix, rem.min(Duration::from_millis(50)))
                .unwrap_or_else(PoisonError::into_inner);
            prefix = guard;
            if timeout.timed_out() && Instant::now() >= deadline {
                break;
            }
        }
        waited
    }

    pub(super) fn end_opening(&self, owner: u64) {
        let mut prefix = self.prefix.lock().unwrap_or_else(PoisonError::into_inner);
        if prefix.opening == Some(owner) {
            prefix.opening = None;
            drop(prefix);
            self.changed.notify_all();
        }
    }

    /// Borrows already-arrived prefix bytes `[start..]` into `dst` without network I/O.
    pub fn read_prefix(&self, start: u64, dst: &mut [u8]) -> usize {
        if dst.is_empty() {
            return 0;
        }
        let (dl, avail) = {
            let prefix = self.prefix.lock().unwrap_or_else(PoisonError::into_inner);
            if start >= prefix.end {
                return 0;
            }
            let Some(dl) = prefix.source.as_ref().and_then(Weak::upgrade) else {
                return 0;
            };
            (dl, prefix.end - start)
        };
        let want = usize::try_from(avail).unwrap_or(usize::MAX).min(dst.len());
        dl.read_held(start, &mut dst[..want])
    }
}

struct TransferEntry {
    transfer: Arc<LiveTransfer>,
    readers: usize,
}

/// Registry of active live transfers scoped by `(account_epoch, signed_in, quality)`.
#[derive(Default)]
pub struct AudioTransfers {
    active: Mutex<HashMap<(TransferScope, TransferKey), TransferEntry>>,
}

/// Keeps a registry slot alive until the participating download finishes or drops.
pub struct TransferGuard {
    registry: Arc<AudioTransfers>,
    scope: TransferScope,
    key: TransferKey,
    transfer: Arc<LiveTransfer>,
}

impl TransferGuard {
    pub fn transfer(&self) -> &Arc<LiveTransfer> {
        &self.transfer
    }
}

impl Drop for TransferGuard {
    fn drop(&mut self) {
        let mut active = self
            .registry
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let full_key = (self.scope, self.key.clone());
        if let Some(entry) = active.get_mut(&full_key)
            && Arc::ptr_eq(&entry.transfer, &self.transfer)
        {
            entry.readers = entry.readers.saturating_sub(1);
            if entry.readers == 0 {
                active.remove(&full_key);
            }
        }
    }
}

impl AudioTransfers {
    pub fn new() -> Self {
        Self::default()
    }

    /// Drops entries from stale account or quality scopes.
    pub fn retain_scope(&self, scope: TransferScope) {
        let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        active.retain(|(s, _), _| *s == scope);
    }

    /// Joins or opens a live transfer slot for `(scope, key)`.
    pub fn join(
        self: &Arc<Self>,
        scope: TransferScope,
        key: TransferKey,
        url: &str,
        headers: &[(String, String)],
        size: u64,
    ) -> Option<TransferGuard> {
        if size == 0 || url.is_empty() {
            return None;
        }
        let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        let full_key = (scope, key.clone());
        if let Some(entry) = active.get_mut(&full_key) {
            if !entry.transfer.matches(url, headers, size) {
                return None;
            }
            entry.readers += 1;
            let transfer = Arc::clone(&entry.transfer);
            return Some(TransferGuard {
                registry: Arc::clone(self),
                scope,
                key,
                transfer,
            });
        }
        let transfer = Arc::new(LiveTransfer::new(url.to_owned(), headers.to_vec(), size));
        active.insert(
            full_key,
            TransferEntry {
                transfer: Arc::clone(&transfer),
                readers: 1,
            },
        );
        Some(TransferGuard {
            registry: Arc::clone(self),
            scope,
            key,
            transfer,
        })
    }
}

pub(super) fn next_transfer_owner() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

pub struct Source {
    pub url: String,
    /// Length YouTube reports up front, or 0 if it did not.
    pub size: u64,
    pub headers: Vec<(String, String)>,
    /// Its first bytes, fetched ahead from the same URL, or none.
    pub head: Vec<u8>,
    /// SABR byte-range session when YouTube offered no direct URL.
    pub sabr: Option<Arc<crate::streams::sabr::SabrSession>>,
}

/// Asks YouTube again for the stream, as googlevideo sometimes serves a URL's
/// first megabyte and refuses the rest. Told whether the last fresh URL was
/// refused too. Runs on the download thread, so may block.
pub type Refresh = Box<dyn FnMut(bool) -> Result<Source, String> + Send>;

/// Each file a live download plays from or is being kept as, once per
/// download, as repeat-one opens one file for both the current and next.
static IN_USE: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Holds a path in `IN_USE` until dropped.
pub(crate) struct InUse(PathBuf);

impl InUse {
    pub(crate) fn new(path: &Path) -> Self {
        lock_in_use().push(path.to_owned());
        Self(path.to_owned())
    }
}

impl Drop for InUse {
    fn drop(&mut self) {
        let mut held = lock_in_use();
        if let Some(i) = held.iter().position(|p| *p == self.0) {
            held.swap_remove(i);
        }
    }
}

fn lock_in_use() -> std::sync::MutexGuard<'static, Vec<PathBuf>> {
    IN_USE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether a download is playing `path` or writing it out, so it must stay.
pub fn in_use(path: &Path) -> bool {
    lock_in_use().iter().any(|p| p == path)
}

#[derive(Default)]
pub struct Download {
    state: Mutex<DownloadState>,
    changed: Condvar,
    /// Wakes async SABR token/reload waits immediately when cancelled.
    cancel: Arc<crate::streams::sabr::Cancel>,
    /// A file read in place, set before `done`.
    file: OnceLock<File>,
    /// The URL it started from, which a replay is matched on; empty for a file.
    url: String,
    /// The file it reads or is kept as, held in use while it lives.
    _in_use: Option<InUse>,
}

impl Download {
    fn lock(&self) -> MutexGuard<'_, DownloadState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn sized(size: u64) -> Self {
        let download = Self::default();
        download.lock().total = size;
        download
    }

    fn start_with(
        mut source: Source,
        refresh: Refresh,
        keep: Option<Keep>,
        pacing: Pacing,
        transfer: Option<TransferGuard>,
        redirected_url: Option<String>,
    ) -> Arc<Self> {
        // Kept streams up to 64 MiB stay whole to be written out; others window past 4 MiB.
        let limit = if keep.is_some() {
            KEPT_WINDOW_FROM
        } else {
            WINDOW_FROM
        };
        let window = source.size > limit;
        let keep = keep.filter(|_| !window);
        let mut download = Self {
            url: source.url.clone(),
            _in_use: keep.as_ref().map(|keep| InUse::new(&keep.path)),
            ..Self::sized(source.size)
        };
        let state = download
            .state
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        state.window = window;
        state.can_spill = keep.is_some() && source.size > WINDOW_FROM;
        state.pacing = pacing;
        // `run` carries on after the bytes held. Taken, as the source is kept
        // for refreshes all song long.
        let head = std::mem::take(&mut source.head);
        if !head.is_empty() && head.len() <= CHUNK as usize {
            state.blocks.insert(0, Arc::new(head));
        } else {
            state.put(0, &head);
        }
        let download = Arc::new(download);
        let worker = Arc::clone(&download);
        thread::Builder::new()
            .name("stream-download".into())
            .spawn(move || worker.run_shared(source, refresh, keep, transfer, redirected_url))
            .expect("download thread spawns");
        download
    }

    /// Starts a paced active stream download, with an optional shared `TransferGuard` and
    /// pre-learned 302 base URL; with `keep`, written out once whole unless windowed.
    pub fn start_shared(
        source: Source,
        refresh: Refresh,
        keep: Option<Keep>,
        paused: bool,
        transfer: Option<TransferGuard>,
        redirected_url: Option<String>,
    ) -> Arc<Self> {
        Self::start_with(
            source,
            refresh,
            keep,
            Pacing {
                paced: true,
                paused,
                upcoming_cap: None,
                ..Pacing::default()
            },
            transfer,
            redirected_url,
        )
    }

    /// Starts a paced download for a queued next track, capped at 512 KiB (256 KiB
    /// while paused) until promoted.
    pub fn start_upcoming(
        source: Source,
        refresh: Refresh,
        keep: Option<Keep>,
        paused: bool,
    ) -> Arc<Self> {
        Self::start_with(
            source,
            refresh,
            keep,
            Pacing {
                paced: true,
                paused,
                upcoming_cap: Some(UPCOMING_LIMIT),
                ..Pacing::default()
            },
            None,
            None,
        )
    }

    /// Updates paused pacing (`256 KiB` cushion while paused, `1.5 MiB` while playing).
    pub fn set_paused(&self, paused: bool) {
        let mut state = self.lock();
        if state.pacing.paused != paused {
            state.pacing.paused = paused;
            drop(state);
            self.changed.notify_all();
        }
    }

    /// Lifts the upcoming cap and applies `paused` once a queued track becomes active.
    pub fn promote_from_upcoming(&self, paused: bool) {
        let mut state = self.lock();
        if state.pacing.upcoming_cap.take().is_some() || state.pacing.paused != paused {
            state.pacing.paused = paused;
            drop(state);
            self.changed.notify_all();
        }
    }

    /// Serves `path`; a file that won't open fails the first read. Opened off
    /// the calling thread, as a sleeping disk or share can take seconds to answer.
    pub fn open(path: PathBuf) -> Arc<Self> {
        let download = Arc::new(Self {
            _in_use: Some(InUse::new(&path)),
            ..Self::default()
        });
        let worker = Arc::clone(&download);
        let task = move || {
            let opened = File::open(&path).and_then(|f| Ok((f.metadata()?.len(), f)));
            let mut state = worker.lock();
            match opened {
                Ok((len, file)) => {
                    let _ = worker.file.set(file);
                    state.total = len;
                    state.done = true;
                }
                Err(e) => state.error = Some(format!("couldn't open the file: {e}")),
            }
            drop(state);
            worker.changed.notify_all();
        };
        if let Some(rt) = crate::http::runtime() {
            rt.spawn_blocking(task);
        } else {
            thread::Builder::new()
                .name("file-open".into())
                .spawn(task)
                .expect("file thread spawns");
        }
        download
    }

    /// Streams the download straight into `file`, borrowing bytes and redirects from a live transfer.
    pub fn fetch_to_shared(
        source: Source,
        refresh: Refresh,
        file: &mut File,
        cancel: Arc<crate::streams::sabr::Cancel>,
        transfer: Option<TransferGuard>,
        redirected_url: Option<String>,
    ) -> Result<(), FetchFileError> {
        download::fetch_to(source, refresh, file, cancel, transfer, redirected_url)
    }

    // Copies already-held bytes starting at `offset` into `dst` without blocking.
    pub(super) fn read_held(&self, offset: u64, dst: &mut [u8]) -> usize {
        if dst.is_empty() {
            return 0;
        }
        let state = self.lock();
        if state.cancelled {
            return 0;
        }
        if let Some(file) = self.file.get() {
            drop(state);
            return file.seek_read(dst, offset).unwrap_or(0);
        }
        let b = offset / CHUNK;
        if state.is_spilled(b)
            && let Some(spill) = state.spill.clone()
        {
            let block_end = (b + 1).saturating_mul(CHUNK).min(state.total);
            let avail = usize::try_from(block_end.saturating_sub(offset)).unwrap_or(usize::MAX);
            let to_read = dst.len().min(avail);
            drop(state);
            return spill.seek_read(&mut dst[..to_read], offset).unwrap_or(0);
        }
        let Some(block) = state.blocks.get(&b) else {
            return 0;
        };
        let Some(held) = block.get((offset % CHUNK) as usize..) else {
            return 0;
        };
        let n = dst.len().min(held.len());
        dst[..n].copy_from_slice(&held[..n]);
        n
    }

    /// Stops the download and fails any blocked read.
    pub fn cancel(&self) {
        let mut state = self.lock();
        state.cancelled = true;
        // Nothing reads a cancelled download, though a slot or a thread
        // waiting on the network may hold it a while yet.
        let blocks = std::mem::take(&mut state.blocks);
        let spilled = std::mem::take(&mut state.spilled);
        let spill = state.spill.take();
        drop(state);
        drop(blocks);
        drop(spilled);
        drop(spill);
        self.cancel.cancel();
        self.changed.notify_all();
    }

    /// Where the bytes held from the read position run to, as a fraction of
    /// the stream.
    pub fn progress(&self) -> f32 {
        let state = self.lock();
        if state.done {
            1.0
        } else if state.total == 0 {
            0.0
        } else {
            state.run_end(state.pos) as f32 / state.total as f32
        }
    }

    /// Whether all of `url` is held in memory, so it can play again from
    /// there. A cancelled download is emptied, even one that was done.
    pub fn whole(&self, url: &str) -> bool {
        let state = self.lock();
        !self.url.is_empty() && self.url == url && state.done && !state.cancelled
    }

    /// Whether this live (non-cancelled, non-failed, non-abandoned) download is fetching `url`.
    pub fn reusable(&self, url: &str) -> bool {
        let state = self.lock();
        !self.url.is_empty()
            && self.url == url
            && !state.cancelled
            && !state.abandoned
            && state.error.is_none()
    }

    /// Whether it gave up on a connection that stopped answering, rather
    /// than on a refusal or a bad file.
    pub fn dropped(&self) -> bool {
        self.lock().dropped
    }

    /// The stream's length, or 0 while unknown.
    pub(super) fn total(&self) -> u64 {
        self.lock().total
    }

    pub fn reader(self: &Arc<Self>) -> StreamReader {
        let mut state = self.lock();
        state.readers += 1;
        state.abandoned = false;
        drop(state);
        StreamReader {
            download: Arc::clone(self),
            pos: 0,
        }
    }
}

pub struct StreamReader {
    download: Arc<Download>,
    pos: u64,
}

impl Read for StreamReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut state = self.download.lock();
        // The download follows the reader, waking only on block changes or unblocked pacing.
        let prev_block = state.pos / CHUNK;
        let wake = state.advance_pos(self.pos);
        let mut initial_evicted = if state.window && state.pos / CHUNK != prev_block {
            state.take_evicted()
        } else {
            Vec::new()
        };
        if wake {
            self.download.changed.notify_all();
        }
        loop {
            if state.cancelled {
                drop(state);
                drop(initial_evicted);
                // Not `Interrupted`, which Symphonia's exact reads retry
                // for ever, hanging the engine on a skip.
                return Err(io::Error::other("download cancelled"));
            }
            if let Some(file) = self.download.file.get() {
                drop(state);
                drop(initial_evicted);
                // Positional, as seeking moves only `pos`.
                let n = file.seek_read(buf, self.pos)?;
                self.pos += n as u64;
                return Ok(n);
            }
            let b = self.pos / CHUNK;
            if state.is_spilled(b)
                && let Some(spill) = state.spill.clone()
            {
                let block_end = (b + 1).saturating_mul(CHUNK).min(state.total);
                let avail =
                    usize::try_from(block_end.saturating_sub(self.pos)).unwrap_or(usize::MAX);
                let to_read = buf.len().min(avail);
                if to_read > 0 {
                    drop(state);
                    drop(initial_evicted);
                    let n = spill.seek_read(&mut buf[..to_read], self.pos)?;
                    self.pos += n as u64;
                    let mut state = self.download.lock();
                    let wake = state.advance_pos(self.pos);
                    drop(state);
                    if wake {
                        self.download.changed.notify_all();
                    }
                    return Ok(n);
                }
            }
            let block = state.blocks.get(&b);
            let held = block.and_then(|b| b.get((self.pos % CHUNK) as usize..));
            if let Some(held) = held.filter(|h| !h.is_empty()) {
                let n = buf.len().min(held.len());
                buf[..n].copy_from_slice(&held[..n]);
                self.pos += n as u64;
                let prev_block = state.pos / CHUNK;
                let wake = state.advance_pos(self.pos);
                let evicted = if state.window && state.pos / CHUNK != prev_block {
                    state.take_evicted()
                } else {
                    Vec::new()
                };
                drop(state);
                drop(initial_evicted);
                drop(evicted);
                if wake {
                    self.download.changed.notify_all();
                }
                return Ok(n);
            }
            if state.total > 0 && self.pos >= state.total {
                drop(state);
                drop(initial_evicted);
                return Ok(0);
            }
            if let Some(e) = &state.error {
                let err = io::Error::other(e.clone());
                drop(state);
                drop(initial_evicted);
                return Err(err);
            }
            if !initial_evicted.is_empty() {
                drop(state);
                initial_evicted.clear();
                initial_evicted.shrink_to_fit();
                state = self.download.lock();
                continue;
            }
            // Always raise demand before blocking so moov-at-end seeks and
            // Automix intro/tail reads never deadlock under pacing.
            let need = self.pos.saturating_add(1);
            if state.pacing.needed_byte < need || state.pos != self.pos {
                state.pos = self.pos;
                state.pacing.needed_byte = state.pacing.needed_byte.max(need);
                self.download.changed.notify_all();
            }
            state = self
                .download
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl Drop for StreamReader {
    fn drop(&mut self) {
        // A download whose track is dropped is not always cancelled, so a
        // window waiting on its reader would otherwise wait for ever.
        if let Ok(mut state) = self.download.state.lock() {
            state.readers -= 1;
            state.abandoned = state.readers == 0;
        }
        self.download.changed.notify_all();
    }
}

impl Seek for StreamReader {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let total = self.download.lock().total;
        let target = match from {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(n) => self.pos.checked_add_signed(n),
            SeekFrom::End(n) => total.checked_add_signed(n),
        };
        self.pos = target
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek out of range"))?;
        Ok(self.pos)
    }
}

impl MediaSource for StreamReader {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        let total = self.download.lock().total;
        (total > 0).then_some(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) const URL: &str = "https://rr1.googlevideo.com/videoplayback?expire=1&itag=251&clen=4171552&lmt=1700000000000000&n=a";

    #[test]
    fn a_missing_file_fails_to_read() {
        let path = std::env::temp_dir()
            .join("lily-no-such-folder")
            .join("a.flac");
        let mut reader = Download::open(path).reader();
        let e = reader.read(&mut [0; 4]).unwrap_err();
        assert!(e.to_string().contains("couldn't open"), "{e}");
    }

    #[test]
    fn holds_a_file_in_use_while_any_download_has_it() {
        let path = std::env::temp_dir().join("lily-in-use.audio");
        let (current, next) = (InUse::new(&path), InUse::new(&path));
        drop(current);
        assert!(in_use(&path), "the next track still plays it");
        drop(next);
        assert!(!in_use(&path));
    }

    #[test]
    fn a_cancelled_read_fails_for_good() {
        let download = Arc::new(Download::default());
        download.state.lock().unwrap().put(0, &[1; 8]);
        download.cancel();
        let kind = download.reader().read(&mut [0; 4]).unwrap_err().kind();
        assert_ne!(kind, io::ErrorKind::Interrupted, "Symphonia would retry");
        assert_ne!(kind, io::ErrorKind::UnexpectedEof, "not the stream's end");
        assert!(download.state.lock().unwrap().blocks.is_empty());
    }

    #[test]
    fn plays_again_only_a_whole_download_of_the_same_url() {
        let download = Arc::new(Download {
            url: URL.into(),
            ..Download::default()
        });
        download.state.lock().unwrap().put(0, &[1, 2, 3]);
        assert!(!download.whole(URL), "still downloading");
        download.state.lock().unwrap().done = true;
        assert!(download.whole(URL));
        assert!(
            !download.whole(&URL.replace("n=a", "n=b")),
            "another stream"
        );
        download.cancel();
        assert!(!download.whole(URL), "cancelled, so emptied");
    }

    pub(super) const MB: u64 = CHUNK;

    pub(super) fn fill(state: &mut State, block: u64) {
        let len = (state.total - block * MB).min(MB) as usize;
        let at = block * MB + state.held(block) as u64;
        let rest = len - state.held(block);
        state.put(at, &vec![block as u8; rest]);
    }

    #[test]
    fn reads_a_block_held_past_a_gap() {
        let download = Arc::new(Download::sized(4 * MB));
        fill(&mut download.state.lock().unwrap(), 2);
        let next = || download.state.lock().unwrap().next_range();
        let mut reader = download.reader();
        reader.seek(SeekFrom::Start(2 * MB + 1)).unwrap();
        assert_eq!(next(), Some(0), "a seek alone moves nothing");
        let mut buf = [0; 4];
        assert_eq!(reader.read(&mut buf).unwrap(), 4);
        assert_eq!(buf, [2; 4]);
        assert_eq!(next(), Some(3 * MB), "on from where it read");
        reader.seek(SeekFrom::Start(4 * MB)).unwrap();
        assert_eq!(reader.read(&mut buf).unwrap(), 0, "the end, gaps or not");
    }

    #[test]
    fn seeks_within_range_only() {
        let mut reader = Arc::new(Download::default()).reader();
        assert_eq!(reader.seek(SeekFrom::Current(1)).unwrap(), 1);
        assert!(reader.seek(SeekFrom::Current(-2)).is_err(), "before start");
        assert!(reader.seek(SeekFrom::End(-1)).is_err(), "no length yet");
        assert_eq!(reader.seek(SeekFrom::Current(i64::MAX)).unwrap(), 1 << 63);
        assert!(reader.seek(SeekFrom::Current(i64::MAX)).is_ok());
        assert!(
            reader.seek(SeekFrom::Current(i64::MAX)).is_err(),
            "overflow"
        );
    }

    fn paced_state(total: u64, paused: bool, upcoming_cap: Option<u64>) -> DownloadState {
        DownloadState {
            inner: State {
                total,
                ..State::default()
            },
            pacing: Pacing {
                paced: true,
                paused,
                upcoming_cap,
                ..Pacing::default()
            },
            can_spill: false,
            spill: None,
        }
    }

    #[test]
    fn paced_ranges_step_512k_1m_avoid_overflow_and_clamp_to_total() {
        assert_eq!(
            range_end(0, 4 * MB, true, SECOND_RANGE_LEN),
            SECOND_RANGE_LEN,
            "cold unpaused start fetches 0..512 KiB in one range"
        );
        assert_eq!(
            range_end(0, 4 * MB, true, PAUSE_CUSHION),
            INITIAL_RANGE_LEN,
            "cold paused start stops at 256 KiB"
        );
        assert_eq!(
            range_end(HEAD_LEN, 4 * MB, true, PAUSE_CUSHION),
            INITIAL_RANGE_LEN,
            "paused warmed stream stops at 256 KiB"
        );
        assert_eq!(
            range_end(HEAD_LEN, 4 * MB, true, SECOND_RANGE_LEN),
            SECOND_RANGE_LEN,
            "unpaused warmed stream fetches head..512 KiB in one range"
        );
        assert_eq!(
            range_end(INITIAL_RANGE_LEN, 4 * MB, true, SECOND_RANGE_LEN),
            SECOND_RANGE_LEN
        );
        assert_eq!(range_end(SECOND_RANGE_LEN, 4 * MB, true, MB), MB);
        assert_eq!(range_end(MB, 4 * MB, true, 2 * MB), 2 * MB);
        assert_eq!(range_end(0, 100 * 1024, true, SECOND_RANGE_LEN), 100 * 1024);
        assert_eq!(range_end(0, 4 * MB, false, u64::MAX), MB);
        assert_eq!(range_end(0, 0, true, u64::MAX), u64::MAX);
        // Near u64::MAX must never overflow.
        let near_max = u64::MAX - 10;
        assert_eq!(range_end(near_max, u64::MAX, false, u64::MAX), u64::MAX);
    }

    #[test]
    fn paused_start_holds_at_256k_unpaused_holds_at_512k_then_bursts_in_4m_refills() {
        let mut state = paced_state(16 * MB, true, None);
        assert_eq!(state.allowed_end(), PAUSE_CUSHION);
        assert!(!state.should_wait(0));
        assert!(state.should_wait(PAUSE_CUSHION));

        state.pacing.paused = false;
        assert_eq!(state.allowed_end(), SECOND_RANGE_LEN);
        assert!(!state.should_wait(INITIAL_RANGE_LEN));
        assert!(state.should_wait(SECOND_RANGE_LEN));

        state.pos = START_THRESHOLD;
        assert_eq!(state.allowed_end(), REFILL_LEN);
        assert!(!state.should_wait(SECOND_RANGE_LEN));
        assert!(!state.should_wait(3 * MB));
        assert!(state.should_wait(REFILL_LEN));

        // Trailing remainder under 4 MiB merges into the previous refill.
        let mut short = paced_state(7 * MB, false, None);
        short.pos = START_THRESHOLD;
        assert_eq!(short.allowed_end(), 7 * MB);
    }

    #[test]
    #[ignore = "offline range replay using only file lengths"]
    fn benchmark_upcoming_ranges() {
        let sizes: Vec<u64> = match std::env::var_os("LILY_BENCH_AUDIO") {
            Some(dir) => std::fs::read_dir(dir)
                .unwrap()
                .flatten()
                .filter(|entry| entry.path().extension().is_some_and(|e| e == "audio"))
                .filter_map(|entry| entry.metadata().ok())
                .filter(|meta| meta.is_file() && meta.len() > 0)
                .map(|meta| meta.len())
                .collect(),
            None => vec![HEAD_LEN / 2, 350_000, 800_000, 4 * MB, 8 * MB],
        };
        // Start from an already warmed head and discard before promotion.
        // Decoder demand is deliberately absent. No network or audio reads.
        let replay = |cap| {
            let mut bytes = 0;
            let mut requests = 0;
            for &size in &sizes {
                let state = paced_state(size, false, Some(cap));
                let mut pos = HEAD_LEN.min(size);
                while pos < size && !state.should_wait(pos) {
                    pos = range_end(pos, size, true, state.allowed_end());
                    requests += 1;
                }
                bytes += pos;
            }
            (bytes, requests)
        };
        let (old, before) = replay(CHUNK);
        let (new, after) = replay(UPCOMING_LIMIT);
        assert!(new <= old && after <= before);
        eprintln!(
            "{} warmed direct streams, bytes including heads {old} -> {new}, additional ranges {before} -> {after}",
            sizes.len()
        );
    }

    #[test]
    fn upcoming_cap_holds_at_512k_until_promoted_and_demand_overrides_both() {
        let mut state = paced_state(4 * MB, false, Some(UPCOMING_LIMIT));
        state.put(0, &[0; HEAD_LEN as usize]);
        let mut ranges = 0;
        while let Some(start) = state.next_range().filter(|&off| !state.should_wait(off)) {
            let end = range_end(start, state.total, true, state.allowed_end());
            let mut at = start;
            while at < end {
                let n = (end - at).min(64 * 1024);
                state.put(at, &[0; 64 * 1024][..n as usize]);
                at += n;
            }
            ranges += 1;
        }
        assert_eq!(ranges, 1, "one range after a warm head");
        assert_eq!(state.run_end(0), 512 * 1024);
        assert_eq!(state.blocks[&0].capacity(), 512 * 1024);

        // Automix's intro scan can cross the cap, even before promotion.
        state.pacing.needed_byte = UPCOMING_LIMIT + 1;
        assert!(!state.should_wait(UPCOMING_LIMIT));
        state.pacing.needed_byte = 0;

        state.pacing.paused = true;
        assert_eq!(state.allowed_end(), PAUSE_CUSHION);
        assert!(state.should_wait(PAUSE_CUSHION));

        // Demand floor overrides both upcoming and paused caps.
        state.pos = 3 * MB;
        state.pacing.needed_byte = 3 * MB + 1;
        assert_eq!(state.allowed_end(), 3 * MB + 1);
        assert!(!state.should_wait(3 * MB));

        let download = Arc::new(Download::sized(4 * MB));
        {
            let mut s = download.lock();
            s.pacing = Pacing {
                paced: true,
                paused: true,
                upcoming_cap: Some(UPCOMING_LIMIT),
                ..Pacing::default()
            };
            s.pos = START_THRESHOLD;
        }
        download.promote_from_upcoming(false);
        let s = download.lock();
        assert_eq!(s.pacing.upcoming_cap, None);
        assert!(!s.pacing.paused);
        assert_eq!(s.allowed_end(), 4 * MB);
    }

    #[test]
    fn long_kept_stream_paces_and_spills_completed_blocks_to_temp_file() {
        let mut state = paced_state(16 * MB, false, Some(UPCOMING_LIMIT));
        state.can_spill = true;
        assert_eq!(
            state.allowed_end(),
            UPCOMING_LIMIT,
            "queued, it stays capped"
        );
        state.pacing.upcoming_cap = None;
        assert_eq!(
            state.allowed_end(),
            SECOND_RANGE_LEN,
            "the start still ramps"
        );
        state.pos = 3 * MB;
        assert_eq!(
            state.allowed_end(),
            2 * REFILL_LEN,
            "long kept stream stays paced in 4 MiB bursts instead of fetching all 16 MiB"
        );
        state.pacing.paused = true;
        assert_eq!(
            state.allowed_end(),
            3 * MB + PAUSE_CUSHION,
            "a pause still holds it"
        );
        for block in 3..16 {
            fill(&mut state, block);
        }
        assert_eq!(state.next_range(), Some(0));

        // Spill completed blocks behind `pos` to the delete-on-close temp file and read them back.
        let download = Arc::new(Download::sized(6 * MB));
        {
            let mut s = download.lock();
            s.can_spill = true;
            for block in 0..4 {
                fill(&mut s, block);
            }
            s.pos = 2 * MB;
        }
        download.spill_completed();
        {
            let s = download.lock();
            assert!(s.is_spilled(0) && s.is_spilled(1));
            assert!(!s.blocks.contains_key(&0) && !s.blocks.contains_key(&1));
            assert!(!s.is_spilled(2) && s.blocks.contains_key(&2));
            assert_eq!(s.run_end(0), 4 * MB);
            assert_eq!(s.next_range(), Some(4 * MB));
        }
        let mut reader = download.reader();
        let mut buf = [0u8; 8];
        reader.seek(SeekFrom::Start(MB + 123)).unwrap();
        assert_eq!(reader.read(&mut buf).unwrap(), 8);
        assert_eq!(buf, [1u8; 8], "reads spilled block back verbatim");
        download.cancel();
        assert!(download.lock().spill.is_none());
    }

    #[test]
    fn windowed_reader_evicts_old_blocks_even_during_final_tail() {
        let download = Arc::new(Download::sized(6 * MB));
        {
            let mut s = download.lock();
            s.window = true;
            for block in 0..6 {
                fill(&mut s, block);
            }
            s.pos = 3 * MB;
            assert_eq!(s.next_range(), None, "final 3 MiB already held");
        }
        let mut reader = download.reader();
        reader.seek(SeekFrom::Start(4 * MB)).unwrap();
        let mut buf = [0u8; 4];
        assert_eq!(reader.read(&mut buf).unwrap(), 4);
        let s = download.lock();
        assert!(
            !s.blocks.contains_key(&0) && !s.blocks.contains_key(&1) && !s.blocks.contains_key(&2)
        );
        assert!(s.blocks.contains_key(&3) && s.blocks.contains_key(&4));
    }

    #[test]
    fn paused_short_file_seek_near_end_skips_prefix_backfill_until_unpaused() {
        let mut state = paced_state(4 * MB, true, None);
        state.pos = 3 * MB;
        fill(&mut state, 3);
        assert_eq!(state.next_range(), Some(0));
        assert!(state.should_wait(0), "paused skips prefix backfill");

        state.pacing.paused = false;
        assert!(!state.should_wait(0), "unpausing resumes prefix backfill");
    }

    #[test]
    fn stream_reader_blocking_read_raises_demand_preventing_moov_at_end_deadlock() {
        let download = Arc::new(Download::sized(4 * MB));
        {
            let mut state = download.lock();
            state.pacing = Pacing {
                paced: true,
                paused: true,
                upcoming_cap: Some(UPCOMING_LIMIT),
                ..Pacing::default()
            };
            state.put(0, &vec![0u8; PAUSE_CUSHION as usize]);
        }
        let mut reader = download.reader();
        let worker = thread::spawn(move || {
            reader.seek(SeekFrom::Start(3 * MB + 100)).unwrap();
            let mut buf = [0u8; 4];
            let n = reader.read(&mut buf).unwrap();
            (n, buf)
        });

        let state = download.lock();
        let (mut state, _) = download
            .changed
            .wait_timeout_while(state, std::time::Duration::from_secs(5), |s| {
                s.pacing.needed_byte < 3 * MB + 101
            })
            .unwrap();
        assert!(state.pacing.needed_byte >= 3 * MB + 101);
        assert!(!state.should_wait(3 * MB), "demand unblocks moov block");
        fill(&mut state, 3);
        drop(state);
        download.changed.notify_all();

        let (n, buf) = worker.join().unwrap();
        assert_eq!((n, buf), (4, [3; 4]));
        assert_eq!(
            download.lock().pacing.needed_byte,
            0,
            "demand cleared once satisfied"
        );
    }

    #[test]
    fn advance_pos_wakes_only_on_block_change_or_unblocked_pacing() {
        let mut state = paced_state(16 * MB, false, None);
        for b in 0..4 {
            fill(&mut state, b);
        }
        state.pos = 2 * MB;
        assert_eq!(state.next_range(), Some(4 * MB));
        assert!(state.should_wait(4 * MB));

        // Sub-block reads while pacing stays blocked must not spuriously wake.
        assert!(!state.advance_pos(2 * MB + 4_096));
        assert!(!state.advance_pos(2 * MB + 512 * 1024 - 1));
        // Crossing `2.5 MiB` pushes `pos + 1.5 MiB >= 4 MiB`, opening the next 4 MiB refill.
        assert!(state.advance_pos(2 * MB + 512 * 1024));
        assert!(!state.advance_pos(2 * MB + 512 * 1024 + 4_096));
        // Crossing into the next 1 MiB block wakes for window/range updates.
        assert!(state.advance_pos(3 * MB));
        state.done = true;
        assert!(!state.advance_pos(4 * MB));
    }

    #[test]
    fn audio_transfers_shares_live_prefix_and_isolates_scopes() {
        let registry = Arc::new(AudioTransfers::new());
        let scope_a = TransferScope {
            account_epoch: 1,
            signed_in: true,
            quality: crate::settings::Quality::High,
        };
        let scope_b = TransferScope {
            account_epoch: 2,
            ..scope_a
        };
        let key = TransferKey {
            video_id: "dQw4w9WgXcQ".into(),
            itag: 251,
        };
        let guard1 = registry
            .join(scope_a, key.clone(), URL, &[], 4 * MB)
            .unwrap();
        let guard2 = registry
            .join(scope_a, key.clone(), URL, &[], 4 * MB)
            .unwrap();
        assert!(Arc::ptr_eq(guard1.transfer(), guard2.transfer()));
        let live = |scope: TransferScope| {
            registry
                .active
                .lock()
                .unwrap()
                .contains_key(&(scope, key.clone()))
        };
        assert!(!live(scope_b), "different account epoch is isolated");

        let dl = Arc::new(Download::sized(4 * MB));
        dl.lock().put(0, &[0xAB; 1024]);
        guard1.transfer().publish_download(&dl, 1024);
        assert_eq!(guard2.transfer().prefix.lock().unwrap().end, 1024);
        guard1
            .transfer()
            .record_redirect("https://rr2.googlevideo.com/videoplayback?itag=251".into());
        assert_eq!(
            guard2.transfer().redirected_url().as_deref(),
            Some("https://rr2.googlevideo.com/videoplayback?itag=251")
        );

        let mut borrowed = [0u8; 512];
        assert_eq!(guard2.transfer().read_prefix(256, &mut borrowed), 512);
        assert_eq!(borrowed, [0xAB; 512]);

        drop(guard1);
        assert!(live(scope_a));
        registry.retain_scope(scope_b);
        assert!(!live(scope_a));
        drop(guard2);
    }

    #[test]
    fn only_a_publishing_start_claims_the_opening() {
        let transfer = LiveTransfer::new(URL.into(), Vec::new(), 4 * MB);
        let cancel = crate::streams::sabr::Cancel::default();
        let now = Instant::now();
        assert!(!transfer.wait_for_start(1, 0, now, false, &cancel));
        assert_eq!(
            transfer.prefix.lock().unwrap().opening,
            None,
            "a file sink never claims"
        );
        assert!(!transfer.wait_for_start(2, 0, now, true, &cancel));
        let soon = Instant::now() + Duration::from_millis(20);
        assert!(
            transfer.wait_for_start(1, 0, soon, false, &cancel),
            "a file sink follows the publisher"
        );
        transfer.end_opening(2);
        assert_eq!(transfer.prefix.lock().unwrap().opening, None);
    }

    #[test]
    fn paused_start_honours_pause_cushion_from_the_start() {
        let source = Source {
            url: URL.into(),
            size: 4 * MB,
            headers: Vec::new(),
            head: vec![0; PAUSE_CUSHION as usize],
            sabr: None,
        };
        let download = Download::start_shared(
            source,
            Box::new(|_| Err("no refresh".into())),
            None,
            true,
            None,
            None,
        );
        {
            let state = download.lock();
            assert!(state.pacing.paused);
            assert_eq!(state.next_range(), Some(PAUSE_CUSHION));
            assert!(state.should_wait(PAUSE_CUSHION));
        }
        download.cancel();
    }

    #[test]
    fn reopening_a_reader_clears_abandoned_flag() {
        let download = Arc::new(Download::sized(4 * MB));
        let first = download.reader();
        assert_eq!(download.lock().readers, 1);
        assert!(!download.lock().abandoned);
        drop(first);
        assert_eq!(download.lock().readers, 0);
        assert!(download.lock().abandoned);

        let second = download.reader();
        assert_eq!(download.lock().readers, 1);
        assert!(!download.lock().abandoned);
        drop(second);
        assert!(download.lock().abandoned);
    }

    #[test]
    fn open_file_reports_its_total() {
        let path = std::env::temp_dir().join(format!("lily-open-total-{}.bin", std::process::id()));
        let data = [42u8; 1_234];
        std::fs::write(&path, data).unwrap();
        let download = Download::open(path.clone());
        let mut buf = [0u8; 4];
        assert_eq!(download.reader().read(&mut buf).unwrap(), 4);
        assert_eq!(download.total(), data.len() as u64);
        drop(download);
        let _ = std::fs::remove_file(&path);
    }
}
