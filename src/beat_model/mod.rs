//! Beat This! (`final0` int8) downloader, verifier, and CPU runner for Lily's mapped weights format.

mod infer;
mod weights;

use std::{
    fmt,
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, TryLockError,
        atomic::{AtomicBool, AtomicU64, Ordering, fence},
    },
    time::{Duration, Instant},
};

use reqwest::Url;
use sha2::{Digest, Sha256};
use tokio::sync::{Notify, mpsc, watch};

use crate::{http, settings};
use infer::Model;

/// Exact byte length of `lily-beat-v1.bin`.
pub const DOWNLOAD_BYTES: u64 = 20_874_624;
/// Model window length in frames (30 s at 50 fps).
pub const WINDOW_FRAMES: usize = 1500;
/// Slaney mel bands expected per frame.
pub const BANDS: usize = 128;

const MODEL_URL: &str =
    "https://github.com/Visxoz/lily/releases/download/models-v1/lily-beat-v1.bin";
const MODEL_SHA256: &str = "59c47218fb1e5d4ea979e588ff75358c875667f3f4cdf8a0fac2069fc5cdcfe9";
const MODEL_NAME: &str = "lily-beat-v1.bin";

/// Why installing the beat model failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallError {
    Damaged,
    NoRoom,
    Network(String),
    Cancelled,
}

impl fmt::Display for InstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Damaged => f.write_str("the beat model download was damaged"),
            Self::NoRoom => f.write_str("there isn't enough disk space for the beat model"),
            Self::Network(msg) => f.write_str(msg),
            Self::Cancelled => f.write_str("the beat model download was cancelled"),
        }
    }
}

impl std::error::Error for InstallError {}

type InstallState = (f64, Option<Result<PathBuf, InstallError>>);

/// Shared cancellation flag + `Notify` woken as soon as the last caller drops.
struct CancelSignal {
    cancelled: AtomicBool,
    notify: Notify,
}

impl CancelSignal {
    fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            notify: Notify::new(),
        }
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    async fn cancelled(&self) {
        // Enable before re-checking the flag so a concurrent cancel can't be missed.
        let mut notified = std::pin::pin!(self.notify.notified());
        if notified.as_mut().enable() || self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

struct InFlight {
    id: u64,
    rx: watch::Receiver<InstallState>,
    callers: usize,
    cancel: Arc<CancelSignal>,
}

static IN_FLIGHT: Mutex<Option<InFlight>> = Mutex::new(None);
static NEXT_INSTALL_ID: AtomicU64 = AtomicU64::new(1);

struct ClearInFlight(u64);

impl Drop for ClearInFlight {
    fn drop(&mut self) {
        let mut guard = IN_FLIGHT.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.as_ref().is_some_and(|flight| flight.id == self.0) {
            *guard = None;
        }
    }
}

/// Tracks one external caller on `IN_FLIGHT` and cancels once the last caller drops.
struct CallerGuard(u64);

impl Drop for CallerGuard {
    fn drop(&mut self) {
        let cancel = {
            let mut guard = IN_FLIGHT.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(flight) = guard.as_mut().filter(|f| f.id == self.0) {
                flight.callers = flight.callers.saturating_sub(1);
                if flight.callers == 0 {
                    guard.take().map(|f| f.cancel)
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(cancel) = cancel {
            cancel.cancel();
        }
    }
}

/// `%APPDATA%\Lily\models`, where the versioned weights live.
fn folder() -> PathBuf {
    settings::data_dir().join("models")
}

/// Only ever moved in whole once verified, so one present is complete.
pub fn installed() -> Option<PathBuf> {
    installed_in(&folder())
}

fn installed_in(dir: &Path) -> Option<PathBuf> {
    let path = dir.join(MODEL_NAME);
    path.is_file().then_some(path)
}

/// Downloads and verifies the beat model, joining any install already in flight.
pub async fn install(
    progress: impl Fn(f64) + Send + Sync + 'static,
) -> Result<PathBuf, InstallError> {
    if let Some(path) = installed() {
        progress(1.0);
        return Ok(path);
    }
    let (mut rx, _caller) = {
        let mut guard = IN_FLIGHT.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(flight) = guard.as_mut() {
            flight.callers += 1;
            (flight.rx.clone(), CallerGuard(flight.id))
        } else {
            let id = NEXT_INSTALL_ID.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = watch::channel((0.0_f64, None));
            let cancel = Arc::new(CancelSignal::new());
            *guard = Some(InFlight {
                id,
                rx: rx.clone(),
                callers: 1,
                cancel: Arc::clone(&cancel),
            });
            let dir = folder();
            tokio::spawn(async move {
                let _clear = ClearInFlight(id);
                let result = download_into(&dir, &tx, &cancel).await;
                let final_pct = if result.is_ok() { 1.0 } else { tx.borrow().0 };
                let _ = tx.send((final_pct, Some(result)));
            });
            (rx, CallerGuard(id))
        }
    };

    let mut reported = -1.0_f64;
    loop {
        let (pct, done) = rx.borrow_and_update().clone();
        if pct > reported {
            reported = pct;
            progress(pct);
        }
        if let Some(result) = done {
            return result;
        }
        if rx.changed().await.is_err() {
            return Err(InstallError::Cancelled);
        }
    }
}

/// Removes the whole models folder, renaming it aside first so a cut-short delete
/// never leaves a half-gone file that looks installed.
pub fn remove() -> io::Result<()> {
    remove_in(&folder())
}

fn remove_in(dir: &Path) -> io::Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    let trash = settings::partial(dir, "removing");
    fs::rename(dir, &trash)?;
    // Already invisible once renamed; best-effort reclaim on disk.
    let _ = fs::remove_dir_all(&trash);
    Ok(())
}

/// Disk full gets its own error so the UI can tell the user directly; std maps
/// Win32 112 and 39 to `StorageFull`.
fn map_io_err(err: io::Error) -> InstallError {
    if err.kind() == io::ErrorKind::StorageFull {
        InstallError::NoRoom
    } else {
        InstallError::Network(err.to_string())
    }
}

async fn download_into(
    dir: &Path,
    tx: &watch::Sender<InstallState>,
    cancel: &CancelSignal,
) -> Result<PathBuf, InstallError> {
    if cancel.is_cancelled() {
        return Err(InstallError::Cancelled);
    }
    let url = Url::parse(MODEL_URL).map_err(|e| InstallError::Network(e.to_string()))?;
    if !http::is_beat_model_release(&url) {
        return Err(InstallError::Network(
            "refused unexpected beat model URL".into(),
        ));
    }
    let mut response = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(InstallError::Cancelled),
        res = http::beat_model_client().get(url).send() => res
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| InstallError::Network(e.without_url().to_string()))?,
    };

    if let Some(len) = response.content_length()
        && len != DOWNLOAD_BYTES
    {
        return Err(InstallError::Damaged);
    }
    if cancel.is_cancelled() {
        return Err(InstallError::Cancelled);
    }

    // Disk work runs on a blocking thread so a slow disk never stalls a runtime worker.
    let staged = settings::partial(&dir.join(MODEL_NAME), "tmp");
    let (chunks, mut rx) = mpsc::channel(16);
    let writer = tokio::task::spawn_blocking({
        let (dir, staged) = (dir.to_owned(), staged.clone());
        move || {
            fs::create_dir_all(&dir).map_err(map_io_err)?;
            write_verified(
                std::iter::from_fn(|| rx.blocking_recv()),
                &staged,
                DOWNLOAD_BYTES,
                MODEL_SHA256,
            )
        }
    });
    let mut written: u64 = 0;
    let mut last_sent: f64 = 0.0;

    let stream_res: Result<(), InstallError> = async {
        loop {
            let chunk = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(InstallError::Cancelled),
                res = response.chunk() => res
                    .map_err(|e| InstallError::Network(e.without_url().to_string()))?,
            };
            let Some(chunk) = chunk else {
                break;
            };
            written = written.saturating_add(chunk.len() as u64);
            if written > DOWNLOAD_BYTES {
                return Err(InstallError::Damaged);
            }
            // Only fails once the writer has quit, and its join below says why.
            if chunks.send(chunk).await.is_err() {
                break;
            }
            let pct = (written as f64 / DOWNLOAD_BYTES as f64).clamp(0.0, 1.0);
            if pct - last_sent >= 0.005 || written == DOWNLOAD_BYTES {
                last_sent = pct;
                let _ = tx.send((pct, None));
            }
        }
        Ok(())
    }
    .await;

    // Closing the channel ends the writer, which closes the file before anything renames it.
    drop(chunks);
    let wrote = writer
        .await
        .unwrap_or_else(|e| Err(InstallError::Network(e.to_string())));
    // A cancel right up to the commit still wins.
    let outcome = stream_res.and(wrote).and_then(|()| {
        if cancel.is_cancelled() {
            Err(InstallError::Cancelled)
        } else {
            Ok(())
        }
    });
    let dir = dir.to_owned();
    tokio::task::spawn_blocking(move || match outcome {
        Ok(()) => commit_staged(&staged, &dir),
        Err(err) => {
            let _ = fs::remove_file(&staged);
            Err(err)
        }
    })
    .await
    .unwrap_or_else(|e| Err(InstallError::Network(e.to_string())))
}

/// Streams `chunks` into `staged`, deleting it unless its length and SHA-256 match.
fn write_verified<C: AsRef<[u8]>>(
    chunks: impl Iterator<Item = C>,
    staged: &Path,
    len: u64,
    sha256: &str,
) -> Result<(), InstallError> {
    let matched = (|| -> io::Result<bool> {
        let mut file = File::create(staged)?;
        let mut hasher = Sha256::new();
        let mut written: u64 = 0;
        for chunk in chunks {
            let chunk = chunk.as_ref();
            file.write_all(chunk)?;
            hasher.update(chunk);
            written += chunk.len() as u64;
        }
        Ok(written == len && format!("{:x}", hasher.finalize()) == sha256)
    })();
    // The file is closed by now, so Windows lets it go.
    match matched {
        Ok(true) => Ok(()),
        other => {
            let _ = fs::remove_file(staged);
            Err(other.map_or_else(map_io_err, |_| InstallError::Damaged))
        }
    }
}

/// Atomically moves a verified temp file into place and clears older model files.
fn commit_staged(staged: &Path, dir: &Path) -> Result<PathBuf, InstallError> {
    let target = dir.join(MODEL_NAME);
    if let Err(err) = fs::rename(staged, &target) {
        let _ = fs::remove_file(staged);
        return Err(map_io_err(err));
    }
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.file_name().and_then(|n| n.to_str()) == Some(MODEL_NAME) {
                continue;
            }
            if path.is_dir() {
                let _ = fs::remove_dir_all(&path);
            } else {
                let _ = fs::remove_file(&path);
            }
        }
    }
    Ok(target)
}

/// Backoff and retry cap so a broken model won't burn CPU retrying on every song.
const MAX_LOAD_FAILURES: u32 = 3;
const RETRY_COOLDOWN: Duration = Duration::from_secs(30);

struct TrackerState {
    model: Option<Model>,
    last_used: Option<Instant>,
    load_failures: u32,
    retry_after: Option<Instant>,
    last_error: Option<String>,
}

/// Lazily loads the beat model on demand, retrying transient load failures with a cooldown.
pub struct Tracker {
    path: PathBuf,
    state: Mutex<TrackerState>,
    unload_pending: AtomicBool,
    retired: AtomicBool,
}

impl Tracker {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            state: Mutex::new(TrackerState {
                model: None,
                last_used: None,
                load_failures: 0,
                retry_after: None,
                last_error: None,
            }),
            unload_pending: AtomicBool::new(false),
            retired: AtomicBool::new(false),
        }
    }

    fn try_lock(&self) -> Option<MutexGuard<'_, TrackerState>> {
        match self.state.try_lock() {
            Ok(guard) => Some(guard),
            Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }

    fn should_stop(&self, cancel: &AtomicBool) -> bool {
        cancel.load(Ordering::Relaxed)
            || self.retired.load(Ordering::Acquire)
            || self.unload_pending.load(Ordering::Acquire)
    }

    // Drops the loaded model if idle, or tells active inference to drop it on exit.
    pub fn unload(&self) {
        self.unload_pending.store(true, Ordering::SeqCst);
        let Some(mut state) = self.try_lock() else {
            return;
        };
        self.unload_pending.store(false, Ordering::Release);
        state.model = None;
        state.last_used = None;
    }

    // Permanently retires this tracker and blocks until its mapped weights close.
    pub fn retire_and_unload(&self) {
        self.retired.store(true, Ordering::Release);
        self.unload_pending.store(true, Ordering::SeqCst);
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.model = None;
        state.last_used = None;
        self.unload_pending.store(false, Ordering::Release);
    }

    // Drops the model after `max_idle`, or returns how long to wait before retrying.
    pub fn unload_if_idle(&self, now: Instant, max_idle: Duration) -> Option<Duration> {
        let Some(mut state) = self.try_lock() else {
            return Some(max_idle);
        };
        if state.model.is_none() {
            state.last_used = None;
            return None;
        }
        let Some(last_used) = state.last_used else {
            state.model = None;
            return None;
        };
        let elapsed = now.saturating_duration_since(last_used);
        if elapsed >= max_idle {
            state.model = None;
            state.last_used = None;
            None
        } else {
            Some(max_idle - elapsed)
        }
    }

    /// Loads the weights ahead of the first window; returns false if loading fails.
    #[cfg(test)]
    fn prepare(&self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        self.load_locked(&mut state, Instant::now()).is_ok()
    }

    /// Predicts `(beats, downbeats)` logits for a `[1500, 128]` mel spectrogram.
    pub fn predict(
        &self,
        mel: &[f32],
        cancel: &AtomicBool,
    ) -> Result<(Vec<f32>, Vec<f32>), String> {
        if self.should_stop(cancel) {
            return Err("cancelled".to_owned());
        }
        if mel.len() != WINDOW_FRAMES * BANDS {
            return Err(format!(
                "expected {} mel floats, got {}",
                WINDOW_FRAMES * BANDS,
                mel.len()
            ));
        }
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let result = if self.should_stop(cancel) {
            Err("cancelled".to_owned())
        } else {
            match self.load_locked(&mut state, Instant::now()) {
                Ok(model) => model.predict(mel, || self.should_stop(cancel)),
                Err(e) => Err(e),
            }
        };
        if self.unload_pending.swap(false, Ordering::AcqRel) || self.retired.load(Ordering::Acquire)
        {
            state.model = None;
            state.last_used = None;
        } else if let Some(model) = state.model.as_ref() {
            // Each ask is one window, so its scratch goes now; the mapped weights stay warm.
            model.release_workspace();
            state.last_used = Some(Instant::now());
        }
        drop(state);
        // Catch an `unload()` that missed `try_lock()` right before we released the lock.
        fence(Ordering::SeqCst);
        if self.unload_pending.load(Ordering::Acquire) {
            self.unload();
        }
        result
    }

    fn load_locked<'a>(
        &self,
        state: &'a mut TrackerState,
        now: Instant,
    ) -> Result<&'a Model, String> {
        if self.retired.load(Ordering::Acquire) || self.unload_pending.load(Ordering::Acquire) {
            return Err("cancelled".to_owned());
        }
        if state.model.is_none() {
            if state.load_failures >= MAX_LOAD_FAILURES {
                return Err(state
                    .last_error
                    .clone()
                    .unwrap_or_else(|| "beat model unavailable".to_owned()));
            }
            if state.retry_after.is_some_and(|at| now < at) {
                return Err("beat model load cooling down".to_owned());
            }
            if !self.path.is_file() {
                let err = format!("beat model missing at {}", self.path.display());
                state.load_failures = MAX_LOAD_FAILURES;
                state.retry_after = None;
                state.last_error = Some(err.clone());
                return Err(err);
            }
            match Model::load(&self.path) {
                Ok(model) => {
                    if self.retired.load(Ordering::Acquire)
                        || self.unload_pending.load(Ordering::Acquire)
                    {
                        drop(model);
                        return Err("cancelled".to_owned());
                    }
                    state.model = Some(model);
                    state.last_used = Some(now);
                    state.load_failures = 0;
                    state.retry_after = None;
                    state.last_error = None;
                }
                Err(err) => {
                    state.load_failures += 1;
                    state.retry_after = Some(now + RETRY_COOLDOWN);
                    log::warn!("beat model won't load: {err}");
                    state.last_error = Some(err.clone());
                    return Err(err);
                }
            }
        }
        state
            .model
            .as_ref()
            .ok_or_else(|| "beat model unavailable".to_owned())
    }
}

impl crate::audio::BeatTracking for Tracker {
    fn seed(&self, mel: &[f32], cancel: &AtomicBool) -> Result<Option<crate::audio::Seed>, String> {
        let (beats, downbeats) = self.predict(mel, cancel)?;
        Ok(crate::audio::automix_seed(&beats, &downbeats))
    }

    fn unload(&self) {
        Tracker::unload(self);
    }

    fn retire_and_unload(&self) {
        Tracker::retire_and_unload(self);
    }

    fn unload_if_idle(&self, now: Instant, max_idle: Duration) -> Option<Duration> {
        Tracker::unload_if_idle(self, now, max_idle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = settings::partial(
            &std::env::temp_dir().join(format!("lily-beat-{tag}")),
            "dir",
        );
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn write_verified_keeps_exact_match_and_deletes_damaged() {
        let dir = temp_dir("verify");
        let file = dir.join("part");
        let hash = format!("{:x}", Sha256::digest(b"beats"));
        let chunks = || [b"be".as_slice(), b"ats".as_slice()].into_iter();

        assert_eq!(write_verified(chunks(), &file, 5, &hash), Ok(()));
        assert_eq!(fs::read(&file).unwrap(), b"beats");

        assert_eq!(
            write_verified(chunks(), &file, 6, &hash),
            Err(InstallError::Damaged)
        );
        assert!(!file.exists(), "wrong size deletes the file");

        let other = format!("{:x}", Sha256::digest(b"other"));
        assert_eq!(
            write_verified(chunks(), &file, 5, &other),
            Err(InstallError::Damaged)
        );
        assert!(!file.exists(), "wrong hash deletes the file");

        let missing = dir.join("no-such-dir").join("part");
        assert!(matches!(
            write_verified(chunks(), &missing, 5, &hash),
            Err(InstallError::Network(_))
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_commit_and_remove_stay_atomic() {
        let dir = temp_dir("atomic");
        assert!(installed_in(&dir).is_none());

        let old = dir.join("lily-beat-v0.bin");
        fs::write(&old, b"stale").unwrap();
        let staged = settings::partial(&dir.join(MODEL_NAME), "tmp");
        fs::write(&staged, b"fresh").unwrap();

        let target = commit_staged(&staged, &dir).unwrap();
        assert_eq!(installed_in(&dir), Some(target));
        assert!(!old.exists(), "older model versions are pruned");

        remove_in(&dir).unwrap();
        assert!(installed_in(&dir).is_none());
        assert!(!dir.exists());
        // Removing an already-absent folder is a no-op.
        remove_in(&dir).unwrap();
    }

    #[test]
    fn tracker_checks_cancel_and_input_shape() {
        let tracker = Tracker::new(PathBuf::from("nonexistent.bin"));
        let cancel = AtomicBool::new(true);
        assert_eq!(tracker.predict(&[], &cancel).unwrap_err(), "cancelled");
        cancel.store(false, Ordering::Relaxed);
        assert!(
            tracker
                .predict(&[0.0; 10], &cancel)
                .unwrap_err()
                .contains("expected")
        );
        assert!(!tracker.prepare());
    }

    #[test]
    fn tracker_retries_transient_failures_up_to_cap_and_stops_on_missing_file() {
        let dir = temp_dir("retry");
        let missing = Tracker::new(dir.join("missing.bin"));
        let t0 = Instant::now();
        {
            let mut state = missing.state.lock().unwrap();
            let err = missing.load_locked(&mut state, t0).err().expect("missing");
            assert!(err.contains("missing"), "{err}");
            assert_eq!(state.load_failures, MAX_LOAD_FAILURES);
            assert!(state.retry_after.is_none());
            // Missing file stops permanently rather than retrying after cooldown.
            let again = missing
                .load_locked(&mut state, t0 + RETRY_COOLDOWN + Duration::from_secs(1))
                .err()
                .expect("still missing");
            assert!(again.contains("missing"), "{again}");
        }

        let bad_path = dir.join("corrupt.bin");
        fs::write(&bad_path, b"not-a-model").unwrap();
        let corrupt = Tracker::new(bad_path);
        {
            let mut state = corrupt.state.lock().unwrap();
            let first = corrupt.load_locked(&mut state, t0).err().expect("corrupt");
            assert_eq!(state.load_failures, 1);
            assert!(state.retry_after.is_some());

            // Inside the 30 s cooldown it bails without incrementing load_failures.
            let cool = corrupt
                .load_locked(&mut state, t0 + Duration::from_secs(10))
                .err()
                .expect("cooling down");
            assert!(cool.contains("cooling down"), "{cool}");
            assert_eq!(state.load_failures, 1);

            // Second and third attempts after each cooldown hit the retry cap.
            assert!(
                corrupt
                    .load_locked(&mut state, t0 + RETRY_COOLDOWN)
                    .is_err()
            );
            assert_eq!(state.load_failures, 2);
            assert!(
                corrupt
                    .load_locked(&mut state, t0 + RETRY_COOLDOWN * 2)
                    .is_err()
            );
            assert_eq!(state.load_failures, MAX_LOAD_FAILURES);

            // Past the cap it returns the cached failure even after cooldown expires.
            let capped = corrupt
                .load_locked(&mut state, t0 + RETRY_COOLDOWN * 4)
                .err()
                .expect("capped");
            assert_eq!(capped, first);
            assert_eq!(state.load_failures, MAX_LOAD_FAILURES);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancel_signal_wakes_waiters_and_handles_early_cancel() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            let early = CancelSignal::new();
            early.cancel();
            assert!(early.is_cancelled());
            early.cancelled().await;

            let live = Arc::new(CancelSignal::new());
            let waiter = tokio::spawn({
                let live = Arc::clone(&live);
                async move {
                    live.cancelled().await;
                }
            });
            tokio::task::yield_now().await;
            live.cancel();
            waiter.await.unwrap();
        });
    }

    #[test]
    #[ignore = "needs the beat model weights"]
    fn beat_mel_feeds_tracker_into_120bpm_automix_seed() {
        let path = infer::tests::real_weights();
        use crate::audio::{BeatMel, BeatTracking};
        let rate = 48_000.0;
        let pcm = infer::tests::synthetic_120bpm_audio(48_000);
        let mut mel = BeatMel::new(rate, BeatMel::SECONDS).unwrap();
        mel.add(&pcm, 1);
        mel.finish();
        let window = mel.window(0);
        let tracker = Tracker::new(path);
        let seed = tracker
            .seed(&window, &AtomicBool::new(false))
            .expect("tracker runs")
            .expect("120 BPM drum track seeds Automix");
        let grid = seed
            .beats(rate, 0.0, pcm.len())
            .expect("seed fits a steady 120 BPM grid");
        let bpm = 60.0 * rate / grid.period;
        assert!((bpm - 120.0).abs() < 1.0, "expected ~120 BPM, got {bpm:.2}");
        assert!(grid.downbeat.is_some(), "expected 4/4 downbeat phase");
        // Check idle unload and immediate unload clear the loaded model cleanly.
        let now = Instant::now();
        assert!(
            tracker
                .unload_if_idle(now, Duration::from_secs(60))
                .is_some()
        );
        assert!(tracker.state.lock().unwrap().model.is_some());
        assert_eq!(
            tracker.unload_if_idle(now + Duration::from_secs(20), Duration::from_secs(15)),
            None
        );
        assert!(tracker.state.lock().unwrap().model.is_none());
        assert!(tracker.prepare());
        assert!(tracker.state.lock().unwrap().model.is_some());
        tracker.unload();
        assert!(tracker.state.lock().unwrap().model.is_none());
    }

    #[test]
    fn tracker_unload_is_nonblocking_and_retire_prevents_reopen() {
        let tracker = Tracker::new(PathBuf::from("nonexistent.bin"));
        let max_idle = Duration::from_secs(15);
        {
            let _busy = tracker.state.lock().unwrap();
            // Holding the lock simulates active inference so unload must not block.
            tracker.unload();
            assert!(tracker.unload_pending.load(Ordering::Acquire));
            assert_eq!(
                tracker.unload_if_idle(Instant::now(), max_idle),
                Some(max_idle)
            );
        }
        tracker.unload();
        assert!(!tracker.unload_pending.load(Ordering::Acquire));
        assert_eq!(tracker.unload_if_idle(Instant::now(), max_idle), None);

        tracker.retire_and_unload();
        assert!(tracker.retired.load(Ordering::Acquire));
        assert_eq!(
            tracker
                .predict(&vec![0.0; WINDOW_FRAMES * BANDS], &AtomicBool::new(false))
                .unwrap_err(),
            "cancelled"
        );
        let mut state = tracker.state.lock().unwrap();
        assert_eq!(
            tracker
                .load_locked(&mut state, Instant::now())
                .err()
                .as_deref(),
            Some("cancelled")
        );
    }
}
