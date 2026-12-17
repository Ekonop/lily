//! Premium account state and failure backoff across songs; the shared player
//! cache lives in `streams::premium`.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::{http::FetchError, settings, streams::premium};

pub(in crate::app) const PREMIUM_UNKNOWN: u8 = 0;
pub(in crate::app) const PREMIUM_YES: u8 = 1;
pub(in crate::app) const PREMIUM_NO: u8 = 2;
/// Songs in a row without Premium formats before an account not yet known
/// to have Premium counts as without it, as some songs simply have no
/// Premium version.
const NOT_PREMIUM_AFTER: u8 = 3;
/// The same for an account known to have Premium: only a long run of
/// uploads reaches it, and a lapsed subscription soon does.
const LAPSED_AFTER: u8 = 20;
/// Cool-off after repeated Premium request errors.
const PREMIUM_BACKOFF: Duration = Duration::from_secs(10 * 60);
/// Wall-clock interval between background checks of an account without Premium.
const RECHECK_EVERY: u64 = 24 * 60 * 60;
const PREMIUM_MAX_ERRORS: u8 = 3;
/// Session-only miss cap for download batches before short-circuiting to free.
const SOFT_MISS_CAP: u32 = 3;
const MAX_RECHECK_BYTES: u64 = 1024;

#[derive(Serialize, Deserialize)]
struct SavedRecheck {
    #[serde(default)]
    recheck_at: u64,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn recheck_path() -> PathBuf {
    settings::data_dir().join("premium-check.json")
}

fn load_recheck_from(path: &Path) -> u64 {
    settings::read_json_within::<SavedRecheck>(path, MAX_RECHECK_BYTES)
        .map_or(0, |saved| saved.recheck_at)
}

fn save_recheck_to(path: &Path, recheck_at: u64) {
    if recheck_at == 0 {
        let _ = std::fs::remove_file(path);
    } else {
        settings::save_json(path, &SavedRecheck { recheck_at }, "the Premium check time");
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Counters {
    status: u8,
    /// Songs in a row that offered no Premium formats.
    misses: u8,
    /// Premium requests in a row that failed outright.
    errors: u8,
    /// The Premium path is skipped until then, after repeated errors.
    paused_until: Option<Instant>,
    /// Unix epoch seconds for the next background recheck (`0` = unset / due now).
    recheck_at: u64,
    /// Bumped on account reset so stale in-flight tasks drop cleanly.
    epoch: u64,
}

/// Premium audio state shared with background tasks.
pub(in crate::app) struct PremiumShared {
    counters: Mutex<Counters>,
    /// Lock-free snapshots mirrored from `counters` for quick reads.
    status: AtomicU8,
    epoch: AtomicU64,
    /// Session-only miss count for download batches so unknown accounts avoid double-resolving.
    soft_misses: AtomicU32,
    /// Serialises writes to `premium-check.json` so concurrent updates stay ordered.
    persist_lock: Mutex<()>,
    recheck_path: Option<PathBuf>,
}

impl PremiumShared {
    /// `known`: served Premium formats before; `none`: last taken as without
    /// Premium, loading any persisted 24 h recheck timestamp from disk.
    pub(in crate::app) fn new(known: bool, none: bool) -> Self {
        let path = recheck_path();
        let recheck_at = if !known && none {
            load_recheck_from(&path)
        } else {
            0
        };
        Self::with_path(known, none, recheck_at, Some(path))
    }

    fn with_path(known: bool, none: bool, recheck_at: u64, recheck_path: Option<PathBuf>) -> Self {
        let status = match (known, none) {
            (true, _) => PREMIUM_YES,
            (false, true) => PREMIUM_NO,
            (false, false) => PREMIUM_UNKNOWN,
        };
        Self {
            counters: Mutex::new(Counters {
                status,
                misses: 0,
                errors: 0,
                paused_until: None,
                recheck_at: if status == PREMIUM_NO { recheck_at } else { 0 },
                epoch: 0,
            }),
            status: AtomicU8::new(status),
            epoch: AtomicU64::new(0),
            soft_misses: AtomicU32::new(0),
            persist_lock: Mutex::new(()),
            recheck_path,
        }
    }

    pub(in crate::app) fn status(&self) -> u8 {
        self.status.load(Ordering::Acquire)
    }

    /// Account generation snapshot checked before recording any async Premium outcome.
    pub(super) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// For signing in or out: Premium is unknown again, the epoch bumps, and
    /// the last account's play tracking, refusals, and persisted check go.
    pub(in crate::app) fn reset(&self) {
        {
            let mut c = lock(&self.counters);
            c.epoch = c.epoch.wrapping_add(1);
            c.status = PREMIUM_UNKNOWN;
            c.misses = 0;
            c.errors = 0;
            c.paused_until = None;
            c.recheck_at = 0;
            self.epoch.store(c.epoch, Ordering::Release);
            self.status.store(PREMIUM_UNKNOWN, Ordering::Release);
        }
        self.soft_misses.store(0, Ordering::Release);
        self.persist_recheck();
        crate::api::forget_tracking();
        crate::streams::forget_refusals();
    }

    /// Clears the 24 h recheck delay so switching back to High re-probes Premium immediately.
    pub(in crate::app) fn clear_recheck(&self) {
        {
            let mut c = lock(&self.counters);
            c.recheck_at = 0;
        }
        self.soft_misses.store(0, Ordering::Release);
        self.persist_recheck();
    }

    /// Whether to go straight to the free stream.
    pub(super) fn skipped(&self) -> bool {
        let c = lock(&self.counters);
        c.status == PREMIUM_NO || c.paused_until.is_some_and(|until| Instant::now() < until)
    }

    /// Whether a download batch on an unknown account should skip Premium probing for this run.
    pub(super) fn soft_skipped(&self) -> bool {
        self.status() == PREMIUM_UNKNOWN
            && self.soft_misses.load(Ordering::Acquire) >= SOFT_MISS_CAP
    }

    pub(super) fn clear_soft_misses(&self) {
        self.soft_misses.store(0, Ordering::Release);
    }

    pub(super) fn record_soft_miss(&self, epoch: u64) {
        if self.epoch() != epoch {
            return;
        }
        self.soft_misses.fetch_add(1, Ordering::AcqRel);
    }

    /// Claims the background check when due, returning the epoch it belongs to.
    pub(super) fn take_recheck(&self) -> Option<u64> {
        self.take_recheck_at(unix_now())
    }

    fn take_recheck_at(&self, now: u64) -> Option<u64> {
        let claimed = {
            let mut c = lock(&self.counters);
            if c.status != PREMIUM_NO {
                return None;
            }
            // A timestamp over 24 h ahead means the clock went backwards, so recheck now.
            if c.recheck_at > now && c.recheck_at - now <= RECHECK_EVERY {
                return None;
            }
            c.recheck_at = now.saturating_add(RECHECK_EVERY);
            c.epoch
        };
        self.persist_recheck();
        Some(claimed)
    }

    /// Records a confirmed Premium format, clearing any recheck timer and soft misses.
    pub(super) fn record_hit(&self, epoch: u64) {
        let changed = {
            let mut c = lock(&self.counters);
            if c.epoch != epoch {
                return;
            }
            let had_recheck = c.recheck_at != 0;
            c.status = PREMIUM_YES;
            c.misses = 0;
            c.errors = 0;
            c.paused_until = None;
            c.recheck_at = 0;
            self.status.store(PREMIUM_YES, Ordering::Release);
            had_recheck
        };
        self.soft_misses.store(0, Ordering::Release);
        if changed {
            self.persist_recheck();
        }
    }

    /// Counts a non-video song without Premium formats, persisting a 24 h backoff once reached.
    pub(super) fn record_miss(&self, epoch: u64) {
        self.record_miss_at(epoch, unix_now());
    }

    fn record_miss_at(&self, epoch: u64, now: u64) {
        let flipped = {
            let mut c = lock(&self.counters);
            if c.epoch != epoch {
                return;
            }
            c.misses = c.misses.saturating_add(1);
            let limit = if c.status == PREMIUM_YES {
                LAPSED_AFTER
            } else {
                NOT_PREMIUM_AFTER
            };
            if c.misses >= limit {
                c.status = PREMIUM_NO;
                c.recheck_at = now.saturating_add(RECHECK_EVERY);
                self.status.store(PREMIUM_NO, Ordering::Release);
                true
            } else {
                false
            }
        };
        if flipped {
            self.persist_recheck();
        }
    }

    /// Records a negative background recheck, pushing the next check out by 24 h.
    pub(super) fn mark_rechecked(&self, epoch: u64) {
        self.mark_rechecked_at(epoch, unix_now());
    }

    fn mark_rechecked_at(&self, epoch: u64, now: u64) {
        {
            let mut c = lock(&self.counters);
            if c.epoch != epoch {
                return;
            }
            c.recheck_at = now.saturating_add(RECHECK_EVERY);
        }
        self.persist_recheck();
    }

    /// A Premium stream failed, so check the player sooner.
    pub(in crate::app) fn suspect_player(&self) {
        premium::suspect_player();
    }

    pub(super) fn record_error(&self, epoch: u64) {
        let paused = {
            let mut c = lock(&self.counters);
            if c.epoch != epoch {
                return;
            }
            c.errors = c.errors.saturating_add(1);
            if c.errors >= PREMIUM_MAX_ERRORS {
                c.errors = 0;
                c.paused_until = Some(Instant::now() + PREMIUM_BACKOFF);
                true
            } else {
                false
            }
        };
        self.suspect_player();
        if paused {
            premium::diag("Premium requests keep failing; using free streams for 10 minutes");
        }
    }

    fn persist_recheck(&self) {
        let Some(path) = &self.recheck_path else {
            return;
        };
        let _guard = lock(&self.persist_lock);
        let recheck_at = lock(&self.counters).recheck_at;
        save_recheck_to(path, recheck_at);
    }
}

/// `YTM_PREMIUM_DRYRUN=1` times the Premium path while playing free streams.
pub(in crate::app) fn premium_dry_run() -> bool {
    std::env::var_os("YTM_PREMIUM_DRYRUN").is_some()
}

/// The shared trimmed player, rechecked behind the song when due.
pub(super) async fn premium_player() -> Result<Arc<premium::Player>, FetchError> {
    premium::cached_player(false).await
}

/// Like `premium_player`, awaiting a fresh script on mid-stream URL refreshes.
pub(super) async fn premium_player_fresh(
    await_fresh: bool,
) -> Result<Arc<premium::Player>, FetchError> {
    premium::cached_player(await_fresh).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem(known: bool, none: bool) -> PremiumShared {
        PremiumShared::with_path(known, none, 0, None)
    }

    #[test]
    fn only_a_long_run_of_misses_turns_off_a_known_premium_account() {
        let shared = mem(true, false);
        let epoch = shared.epoch();
        let now = 1_750_000_000;
        for _ in 1..LAPSED_AFTER {
            shared.record_miss_at(epoch, now);
        }
        assert_eq!(shared.status(), PREMIUM_YES, "a run of uploads");
        shared.record_hit(epoch);
        for _ in 1..LAPSED_AFTER {
            shared.record_miss_at(epoch, now);
        }
        assert_eq!(
            shared.status(),
            PREMIUM_YES,
            "a Premium song starts the count again"
        );

        shared.record_miss_at(epoch, now);
        assert_eq!(shared.status(), PREMIUM_NO, "a lapsed subscription");
        assert!(shared.skipped());
        assert_eq!(
            shared.take_recheck_at(now + 60),
            None,
            "not due until the 24 h cool-off ends"
        );
    }

    #[test]
    fn checks_again_after_24h_cool_off_or_clock_put_back() {
        let shared = mem(false, false);
        let epoch = shared.epoch();
        let now = 1_750_000_000;
        shared.record_miss_at(epoch, now);
        shared.record_miss_at(epoch, now);
        assert!(!shared.skipped(), "two songs say nothing yet");
        assert_eq!(
            shared.take_recheck_at(now),
            None,
            "nothing to check while unknown"
        );
        shared.record_miss_at(epoch, now);
        assert_eq!(shared.status(), PREMIUM_NO);
        assert!(shared.skipped(), "songs go straight to the free stream");
        assert_eq!(shared.take_recheck_at(now + RECHECK_EVERY - 1), None);

        assert_eq!(
            shared.take_recheck_at(now + RECHECK_EVERY),
            Some(epoch),
            "due once 24 h elapse"
        );
        assert_eq!(
            shared.take_recheck_at(now + RECHECK_EVERY + 1),
            None,
            "only one check at a time"
        );
        // Clock put backwards past 24 h triggers an immediate recheck.
        assert_eq!(shared.take_recheck_at(now), Some(epoch));
        shared.mark_rechecked_at(epoch, now);
        assert_eq!(shared.take_recheck_at(now + 100), None);

        shared.record_hit(epoch);
        assert_eq!(shared.status(), PREMIUM_YES);
        assert!(!shared.skipped());
        shared.record_miss_at(epoch, now);
        assert_eq!(shared.status(), PREMIUM_YES);
    }

    #[test]
    fn reset_bumps_epoch_so_stale_outcomes_are_ignored() {
        let shared = mem(false, false);
        let old = shared.epoch();
        for _ in 0..NOT_PREMIUM_AFTER {
            shared.record_miss_at(old, 1_000);
        }
        assert_eq!(shared.status(), PREMIUM_NO);
        shared.reset();
        assert_eq!(shared.status(), PREMIUM_UNKNOWN);
        assert!(!shared.skipped());
        assert_ne!(shared.epoch(), old);

        // Stale outcomes from before reset cannot mutate the new account.
        shared.record_hit(old);
        assert_eq!(shared.status(), PREMIUM_UNKNOWN);
        for _ in 0..NOT_PREMIUM_AFTER {
            shared.record_miss_at(old, 2_000);
            shared.record_soft_miss(old);
            shared.record_error(old);
        }
        assert_eq!(shared.status(), PREMIUM_UNKNOWN);
        assert!(!shared.skipped());
        assert!(!shared.soft_skipped());
        shared.mark_rechecked_at(old, 2_000);
        assert_eq!(lock(&shared.counters).recheck_at, 0);
    }

    #[test]
    fn persists_recheck_timestamp_and_clears_it_on_high_switch() {
        let dir = std::env::temp_dir().join(format!("lily-premium-check-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("premium-check.json");

        let shared = PremiumShared::with_path(false, false, 0, Some(file.clone()));
        let epoch = shared.epoch();
        let now = 1_750_000_000;
        for _ in 0..NOT_PREMIUM_AFTER {
            shared.record_miss_at(epoch, now);
        }
        assert!(file.is_file());
        let saved = load_recheck_from(&file);
        assert_eq!(saved, now + RECHECK_EVERY);

        // Reloading restores the 24 h cool-off across restarts.
        let reloaded = PremiumShared::with_path(false, true, saved, Some(file.clone()));
        assert_eq!(reloaded.take_recheck_at(now + 100), None);

        // Switching to High clears the persisted timestamp so recheck runs straight away.
        reloaded.clear_recheck();
        assert!(!file.exists());
        assert_eq!(reloaded.take_recheck_at(now + 100), Some(reloaded.epoch()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn soft_misses_short_circuit_batches_without_flipping_no_premium() {
        let shared = mem(false, false);
        let epoch = shared.epoch();
        assert!(!shared.soft_skipped());
        for _ in 0..(SOFT_MISS_CAP - 1) {
            shared.record_soft_miss(epoch);
            assert!(!shared.soft_skipped());
        }
        shared.record_soft_miss(epoch);
        assert!(shared.soft_skipped());
        assert_eq!(
            shared.status(),
            PREMIUM_UNKNOWN,
            "batch soft misses never flip persistent no_premium"
        );

        // A real Premium hit clears soft misses.
        shared.record_hit(epoch);
        assert!(!shared.soft_skipped());
        assert_eq!(shared.soft_misses.load(Ordering::Acquire), 0);
    }
}
