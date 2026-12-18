// Google Cast playback controller, queue lookahead sync, and receiver lifecycle

use std::{
    collections::HashSet,
    future::Future,
    rc::{Rc, Weak},
    time::{Duration, Instant},
};

use slint::{ComponentHandle, ModelRc, SharedString, TimerMode, VecModel};
use tokio::{
    sync::{mpsc, watch},
    task::{AbortHandle, JoinSet},
};

use super::{PREFETCH_FRESH, sleep::Sleep, toast_reason, transport::clamped_seek};
use crate::{
    Api as ApiGlobal, CastDeviceItem, CastState,
    api::Track,
    app::App,
    cast::{
        CastDevice, CastIdleReason, CastItem, CastMediaState, CastMediaStatus, CastSession,
        CastUpdate, CastVolume,
    },
    i18n::tr,
    queue::{Queue, Repeat},
};

// tracks queued ahead on the receiver so playback carries on without gaps
const CAST_AHEAD: usize = 3;
// a receiver that drops again this soon after a rejoin is given up on
const REJOIN_GRACE: Duration = Duration::from_secs(30);
// keeps a couple of played entries before current so quick Previous jumps stay warm
const CAST_BEHIND: usize = 2;
// ignore receiver volume echoes straight after a local drag so the slider stays put
const VOLUME_SETTLE: Duration = Duration::from_secs(1);
// how long the bar waits on a seek, and how near a reported position counts as having taken it
const SEEK_SETTLE: Duration = Duration::from_secs(2);
const SEEK_NEAR: f64 = 1.0;
// a receiver that never names the item it was told to play shouldn't spin forever
const EXPECT_WAIT: Duration = Duration::from_secs(20);

fn uncastable() -> String {
    tr!("Cast devices can't play this song's stream.").to_owned()
}

#[derive(Debug, Clone, PartialEq)]
pub(in crate::app) struct Casting {
    device: CastDevice,
    connected: bool,
    volume: Option<CastVolume>,
}

// a queue entry sent to the receiver, keyed by uid and video id so a version swap reads as stale
#[derive(Debug, Clone)]
struct Sent {
    entry: u64,
    video: String,
    item: CastItem,
    resolved: Instant,
    failed: bool,
}

impl Sent {
    fn new(entry: u64, video: String, item: CastItem) -> Self {
        Self {
            entry,
            video,
            item,
            resolved: Instant::now(),
            failed: false,
        }
    }

    fn reusable(&self, video: &str) -> bool {
        self.reusable_at(video, Instant::now())
    }

    fn reusable_at(&self, video: &str, now: Instant) -> bool {
        !self.failed
            && self.video == video
            && now.saturating_duration_since(self.resolved) < PREFETCH_FRESH
    }
}

// unlike `clamped_seek`, a reported position may sit right on the end
pub(super) fn clamped_position(pos: f64, duration: f64) -> f64 {
    if duration > 0.0 {
        pos.clamp(0.0, duration)
    } else {
        pos.max(0.0)
    }
}

// a status from before the receiver took the seek would drag the bar back
fn holds_seek(target: f64, since: Duration, position: f64) -> bool {
    since < SEEK_SETTLE && (position - target).abs() > SEEK_NEAR
}

fn clock_position(state: CastMediaState, position: f64, reported_at: Instant, at: Instant) -> f64 {
    if state == CastMediaState::Playing {
        position + at.saturating_duration_since(reported_at).as_secs_f64()
    } else {
        position
    }
}

// picks up to CAST_AHEAD entries after `at`, stopping on repeat-one or end-of-song sleep
fn wanted_entries(
    queue: &Queue<Track>,
    at: usize,
    sleep: Option<Sleep>,
    skipped: &HashSet<u64>,
) -> Vec<(u64, Track)> {
    if queue.repeat == Repeat::One || sleep == Some(Sleep::EndOfSong) {
        return Vec::new();
    }
    queue
        .entries_after_with_uid(at)
        .filter(|(uid, _)| !skipped.contains(uid))
        .take(CAST_AHEAD)
        .map(|(uid, track)| (uid, track.clone()))
        .collect()
}

fn cast_device_items(devices: &[CastDevice], active_id: Option<&str>) -> Vec<CastDeviceItem> {
    devices
        .iter()
        .map(|device| CastDeviceItem {
            id: SharedString::from(device.id.as_str()),
            name: match &device.model {
                Some(model) => SharedString::from(format!("{} · {model}", device.name)),
                None => SharedString::from(device.name.as_str()),
            },
            active: active_id == Some(device.id.as_str()),
        })
        .collect()
}

// picking the receiver already in use mustn't reconnect and restart the song
fn device_to_pick(
    devices: &[CastDevice],
    casting: Option<&Casting>,
    id: &str,
) -> Option<CastDevice> {
    if casting.is_some_and(|c| c.device.id == id) {
        return None;
    }
    devices.iter().find(|d| d.id == id).cloned()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CastPauseAction {
    ReplayFromIdle,
    AlreadyIdle,
    Apply {
        hold_state: Option<CastMediaState>,
        send_playing: bool,
        remember_wanted: bool,
    },
}

// while a load is in flight the held state belongs to the old song, so it stays untouched
fn plan_cast_pause(
    paused: bool,
    connected: bool,
    state: CastMediaState,
    loading: bool,
    expecting: bool,
) -> CastPauseAction {
    if state == CastMediaState::Idle && !loading && !expecting {
        return if paused {
            CastPauseAction::AlreadyIdle
        } else {
            CastPauseAction::ReplayFromIdle
        };
    }
    let hold_state = (connected && !loading && !expecting).then_some(if paused {
        CastMediaState::Paused
    } else {
        CastMediaState::Playing
    });
    CastPauseAction::Apply {
        hold_state,
        send_playing: connected && !loading,
        remember_wanted: !connected,
    }
}

// a finish mid-queue is the receiver moving on by itself; only the last one needs us
fn is_finished_last(
    state: CastMediaState,
    idle_reason: Option<CastIdleReason>,
    last_sent: Option<u64>,
    current_entry: Option<u64>,
) -> bool {
    state == CastMediaState::Idle
        && idle_reason == Some(CastIdleReason::Finished)
        && current_entry.is_some()
        && last_sent == current_entry
}

// keeps the set bounded by what the queue still holds
fn prune_skipped(skipped: &mut HashSet<u64>, queue: &Queue<Track>) {
    skipped.retain(|uid| queue.find_uid(*uid).is_some());
}

#[derive(Debug, PartialEq, Eq)]
enum SyncRemovePlan {
    Skip,
    Remove(Vec<i64>),
    Resync,
    Reload,
}

// the receiver may have moved on while we resolved, so ids are only removed when still safe
fn plan_sync_remove(
    item_ids: Option<&[i64]>,
    sent_len: usize,
    cur_pos: Option<usize>,
    trim: usize,
    keep: usize,
    dropping: bool,
) -> SyncRemovePlan {
    if trim == 0 && !dropping {
        return SyncRemovePlan::Skip;
    }
    match item_ids {
        Some(ids) if ids.len() == sent_len && keep <= ids.len() => {
            let safe_trim = trim == 0 || cur_pos.is_some_and(|p| trim <= p);
            let safe_keep = !dropping || cur_pos.is_some_and(|p| p < keep);
            if !safe_trim || !safe_keep {
                return SyncRemovePlan::Resync;
            }
            let mut drop_ids = Vec::new();
            if trim > 0 {
                drop_ids.extend_from_slice(&ids[..trim]);
            }
            if dropping {
                drop_ids.extend_from_slice(&ids[keep..]);
            }
            if drop_ids.is_empty() {
                SyncRemovePlan::Skip
            } else {
                SyncRemovePlan::Remove(drop_ids)
            }
        }
        _ if dropping => SyncRemovePlan::Reload,
        _ => SyncRemovePlan::Skip,
    }
}

pub(in crate::app) struct CastLink {
    session: CastSession,
    loading: Option<AbortHandle>,
    syncing: Option<AbortHandle>,
    resync: bool,
    rejoin_restart: bool,
    rejoined_at: Option<Instant>,
    sent: Vec<Sent>,
    spare: Vec<Sent>,
    skipped: HashSet<u64>,
    expecting: Option<u64>,
    expect_timer: slint::Timer,
    // a seek made while a load was in flight, sent once the receiver confirms the song
    seek: Option<f64>,
    // a seek sent to the receiver and when, held on the bar until a status reports it
    seeked: Option<(Instant, f64)>,
    confirmed: Option<u64>,
    volume_set_at: Option<Instant>,
    wanted: Option<bool>,
    state: CastMediaState,
    position: f64,
    reported_at: Instant,
}

impl CastLink {
    fn new(session: CastSession) -> Self {
        Self {
            session,
            loading: None,
            syncing: None,
            resync: false,
            rejoin_restart: false,
            rejoined_at: None,
            sent: Vec::new(),
            spare: Vec::new(),
            skipped: HashSet::new(),
            expecting: None,
            expect_timer: slint::Timer::default(),
            seek: None,
            seeked: None,
            confirmed: None,
            volume_set_at: None,
            wanted: None,
            state: CastMediaState::Idle,
            position: 0.0,
            reported_at: Instant::now(),
        }
    }

    fn now(&self) -> f64 {
        clock_position(self.state, self.position, self.reported_at, Instant::now())
    }

    fn hold(&mut self, position: f64, state: CastMediaState) {
        self.position = position;
        self.state = state;
        self.reported_at = Instant::now();
    }

    // no load, jump or status for a new song is still on its way
    fn settled(&self) -> bool {
        self.loading.is_none() && self.expecting.is_none()
    }

    fn is_idle(&self) -> bool {
        self.state == CastMediaState::Idle && self.settled()
    }

    fn arm_expect(&self, app: Weak<App>, entry: u64) {
        let session_id = self.session.id();
        self.expect_timer
            .start(TimerMode::SingleShot, EXPECT_WAIT, move || {
                if let Some(app) = app.upgrade() {
                    app.cast_expect_timed_out(session_id, entry);
                }
            });
    }

    fn abort_work(&mut self) {
        if let Some(handle) = self.loading.take() {
            handle.abort();
        }
        if let Some(handle) = self.syncing.take() {
            handle.abort();
        }
    }
}

enum SyncPlan<F> {
    Reused(Sent),
    Resolve {
        entry: u64,
        video: String,
        title: String,
        future: F,
    },
}

// resolves the lookahead at once (at most CAST_AHEAD) and keeps `pending` order
async fn resolve_sync_steps<F>(pending: Vec<SyncPlan<F>>) -> (Vec<Sent>, Vec<(u64, String, String)>)
where
    F: Future<Output = Result<CastItem, String>> + Send + 'static,
{
    type SyncSlot = Option<Result<Sent, (u64, String, String)>>;
    let len = pending.len();
    let mut slots: Vec<SyncSlot> = vec![None; len];
    let mut set = JoinSet::new();
    for (idx, step) in pending.into_iter().enumerate() {
        match step {
            SyncPlan::Reused(sent) => slots[idx] = Some(Ok(sent)),
            SyncPlan::Resolve {
                entry,
                video,
                title,
                future,
            } => {
                set.spawn(async move {
                    let res = match future.await {
                        Ok(item) => Ok(Sent::new(entry, video, item)),
                        Err(err) => Err((entry, title, err)),
                    };
                    (idx, res)
                });
            }
        }
    }
    while let Some(joined) = set.join_next().await {
        if let Ok((done_idx, res)) = joined {
            slots[done_idx] = Some(res);
        }
    }
    let mut items = Vec::with_capacity(len);
    let mut failed = Vec::new();
    for slot in slots.into_iter().flatten() {
        match slot {
            Ok(sent) => items.push(sent),
            Err(err) => failed.push(err),
        }
    }
    (items, failed)
}

impl App {
    pub(in crate::app) fn is_casting(&self) -> bool {
        self.cast_link.borrow().is_some()
    }

    pub(in crate::app) fn is_casting_playing(&self) -> bool {
        self.cast_link
            .borrow()
            .as_ref()
            .is_some_and(|link| link.state == CastMediaState::Playing)
    }

    pub(in crate::app) fn cast_device_name(&self) -> Option<String> {
        if !self.is_casting() {
            return None;
        }
        self.casting
            .borrow()
            .as_ref()
            .map(|c| c.device.name.clone())
    }

    pub(in crate::app) fn cast_position(&self) -> f64 {
        self.cast_link.borrow().as_ref().map_or(0.0, CastLink::now)
    }

    // Cast receivers always play at 1x regardless of local speed settings
    pub(in crate::app) fn effective_speed(&self) -> f64 {
        if self.is_casting() { 1.0 } else { self.speed() }
    }

    pub(super) fn cast_volume(&self) -> Option<CastVolume> {
        self.casting.borrow().as_ref().and_then(|c| c.volume)
    }

    pub(super) fn cast_stopped(&self) -> bool {
        self.cast_link
            .borrow()
            .as_ref()
            .is_none_or(CastLink::is_idle)
            && !self.has_cast_opening()
    }

    fn is_cast_connected(&self) -> bool {
        self.casting.borrow().as_ref().is_some_and(|c| c.connected)
    }

    fn has_cast_opening(&self) -> bool {
        let handle = self.cast_opening.take();
        let active = handle.is_some();
        self.cast_opening.set(handle);
        active
    }

    fn take_cast_opening(&self, id: tokio::task::Id) -> bool {
        let Some(handle) = self.cast_opening.take() else {
            return false;
        };
        if handle.id() == id {
            true
        } else {
            self.cast_opening.set(Some(handle));
            false
        }
    }

    fn is_cast_session(&self, session_id: u64) -> bool {
        self.cast_link
            .borrow()
            .as_ref()
            .is_some_and(|link| link.session.id() == session_id)
    }

    fn take_cast_loading(
        &self,
        session_id: u64,
        task_id: tokio::task::Id,
        generation: u64,
        account: u64,
    ) -> bool {
        let valid = self.is_cast_connected() && {
            let state = self.state.borrow();
            state.playback.generation == generation && state.account == account
        };
        let mut link = self.cast_link.borrow_mut();
        let Some(link) = link.as_mut() else {
            return false;
        };
        if link.session.id() != session_id
            || !link.loading.as_ref().is_some_and(|h| h.id() == task_id)
        {
            return false;
        }
        link.loading = None;
        valid
    }

    fn cast_sync_valid(&self, session_id: u64, task_id: tokio::task::Id, account: u64) -> bool {
        let connected = self.is_cast_connected();
        let same_account = self.state.borrow().account == account;
        let mut link = self.cast_link.borrow_mut();
        let Some(link) = link.as_mut() else {
            return false;
        };
        if link.session.id() != session_id
            || !link.syncing.as_ref().is_some_and(|h| h.id() == task_id)
        {
            return false;
        }
        if !connected || !same_account || !link.settled() || link.state == CastMediaState::Idle {
            link.syncing = None;
            return false;
        }
        true
    }

    // runs a Cast session open/rejoin task and closes the returned session if superseded
    fn spawn_cast_opening<T, F, H>(self: &Rc<Self>, future: F, close_stale: fn(&T), on_done: H)
    where
        T: Send + 'static,
        F: Future<Output = T> + Send + 'static,
        H: FnOnce(Rc<Self>, T) + 'static,
    {
        let task = self.rt.spawn(future);
        let abort = task.abort_handle();
        let task_id = abort.id();
        if let Some(old) = self.cast_opening.replace(Some(abort)) {
            old.abort();
        }
        let app = Rc::downgrade(self);
        let _ = slint::spawn_local(async move {
            let Ok(result) = task.await else {
                return;
            };
            let Some(app) = app.upgrade() else {
                close_stale(&result);
                return;
            };
            if !app.take_cast_opening(task_id) {
                close_stale(&result);
                return;
            }
            on_done(app, result);
        });
    }

    // runs an async Cast load task tied to session, playback generation, and account
    fn spawn_cast_loading<T, F, H>(
        self: &Rc<Self>,
        session_id: u64,
        generation: u64,
        account: u64,
        future: F,
        on_done: H,
    ) where
        T: Send + 'static,
        F: Future<Output = T> + Send + 'static,
        H: FnOnce(Rc<Self>, T) + 'static,
    {
        let task = self.rt.spawn(future);
        let abort = task.abort_handle();
        let task_id = abort.id();
        if let Some(link) = self.cast_link.borrow_mut().as_mut()
            && link.session.id() == session_id
        {
            link.loading = Some(abort);
        } else {
            abort.abort();
            return;
        }
        let app = Rc::downgrade(self);
        let _ = slint::spawn_local(async move {
            let Ok(result) = task.await else {
                return;
            };
            let Some(app) = app.upgrade() else {
                return;
            };
            if !app.take_cast_loading(session_id, task_id, generation, account) {
                return;
            }
            on_done(app, result);
        });
    }

    fn reset_cast_playback_track(
        self: &Rc<Self>,
        track: &Track,
        position: f64,
        playing: bool,
    ) -> u64 {
        let generation = {
            let playback = &mut self.state.borrow_mut().playback;
            playback.generation += 1;
            playback.started = false;
            playback.duration = track.seconds();
            playback.requested_at = None;
            playback.queue_tried = None;
            playback.reopen = None;
            playback.resume = None;
            playback.current_premium = false;
            playback.playing = None;
            playback.playing_item_id = 0;
            playback.playing_from_memory_copy = false;
            // a cast start is a start too, so an old hand-back can't swallow a later replay
            playback.handed_back = None;
            playback.prune_refreshed_clients();
            if playback.exhausted_autoplay_seed.as_deref() != Some(track.id.as_str()) {
                playback.exhausted_autoplay_seed = None;
            }
            playback.generation
        };
        self.present_as(track, position, playing);
        let ui = self.ui();
        ui.set_np_quality(SharedString::new());
        ui.set_np_premium(false);
        self.refresh_stats();
        generation
    }

    pub(in crate::app) fn start_casting(self: &Rc<Self>, device: CastDevice) {
        self.end_story_soundtrack(false);
        // switching receivers hands back paused, so carry the playing state across
        let was_playing = self.is_casting() && !self.is_paused();
        self.stop_casting();
        // the loop goes with the sound as it leaves the PC
        self.set_loop(-1.0, -1.0);
        *self.casting.borrow_mut() = Some(Casting {
            device: device.clone(),
            connected: false,
            volume: None,
        });
        self.sync_cast_ui();
        let name = device.name.clone();
        self.spawn_cast_opening(
            async move { CastSession::open(&device, None).await },
            |opened| {
                if let Ok((session, _)) = opened {
                    session.close(true);
                }
            },
            move |app, opened| match opened {
                Ok((session, updates)) => app.cast_began(session, updates, None, was_playing),
                Err(err) => {
                    *app.casting.borrow_mut() = None;
                    app.sync_cast_ui();
                    app.toast(tr!("Couldn't cast to {}: {}", name, err));
                }
            },
        );
    }

    // stops the receiver app and hands playback back to this PC paused
    pub(in crate::app) fn stop_casting(self: &Rc<Self>) {
        if let Some(opening) = self.cast_opening.take() {
            opening.abort();
        }
        let session = self
            .cast_link
            .borrow()
            .as_ref()
            .map(|link| link.session.clone());
        if let Some(session) = session {
            session.close(true);
        }
        self.cast_ended(false);
    }

    // updates Cast volume immediately in UI and sends SET_VOLUME only on commit
    pub(super) fn set_cast_volume(&self, volume: CastVolume, committed: bool) {
        let volume = CastVolume {
            level: volume.level.clamp(0.0, 1.0),
            muted: volume.muted,
        };
        let session = {
            let mut link = self.cast_link.borrow_mut();
            let Some(link) = link.as_mut() else {
                return;
            };
            link.volume_set_at = Some(Instant::now());
            committed.then(|| link.session.clone())
        };
        if let Some(casting) = self.casting.borrow_mut().as_mut() {
            casting.volume = Some(volume);
        }
        let ui = self.ui();
        let level = volume.level as f32;
        ui.set_volume(level);
        ui.set_muted(volume.muted);
        self.sync_mini_volume(level, volume.muted);
        if let Some(session) = session {
            session.set_volume(volume);
        }
    }

    fn cast_began(
        self: &Rc<Self>,
        session: CastSession,
        mut updates: mpsc::Receiver<CastUpdate>,
        rejoining: Option<CastLink>,
        was_playing: bool,
    ) {
        let position = rejoining
            .as_ref()
            .map_or_else(|| self.position(), CastLink::now);
        let playing = was_playing || self.ui().global::<ApiGlobal>().get_is_playing();
        // read before stop() clears `started`, so the song isn't counted as a second play
        let recorded = self.play_already_recorded();
        let restart = rejoining.as_ref().is_none_or(|old| {
            old.rejoin_restart || old.loading.is_some() || old.expecting.is_some()
        });
        let wanted = rejoining.as_ref().and_then(|old| old.wanted);
        // seek and volume set while the link was down went to the dead session
        let seek = rejoining
            .as_ref()
            .and_then(|old| old.seek)
            .filter(|_| !restart);
        let volume_set_at = rejoining.as_ref().and_then(|old| old.volume_set_at);
        let mut link = CastLink::new(session.clone());
        if let Some(mut old) = rejoining {
            old.abort_work();
            link.hold(old.now(), old.state);
            link.skipped = old.skipped;
            link.rejoined_at = Some(Instant::now());
            link.seeked = seek.map(|at| (Instant::now(), at));
            // restart the echo guard, as the resend lands only now
            link.volume_set_at = volume_set_at.map(|_| Instant::now());
            if restart {
                link.spare = old.sent;
            } else {
                link.sent = old.sent;
            }
        } else {
            // stop local WASAPI output before installing cast_link so stop() hits the local path
            self.stop();
            {
                let playback = &mut self.state.borrow_mut().playback;
                playback.playing = None;
                playback.current_premium = false;
            }
            let ui = self.ui();
            ui.set_np_quality(SharedString::new());
            ui.set_np_premium(false);
        }

        *self.cast_link.borrow_mut() = Some(link);
        self.sync_eq();

        let session_id = session.id();
        let weak = Rc::downgrade(self);
        let listener_session = session.clone();
        let _ = slint::spawn_local(async move {
            while let Some(update) = updates.recv().await {
                let Some(app) = weak.upgrade() else {
                    break;
                };
                if !app.is_cast_session(session_id) {
                    break;
                }
                app.cast_updated(update);
            }
            if let Some(app) = weak.upgrade()
                && app.is_cast_session(session_id)
            {
                app.cast_lost(listener_session);
            }
        });

        if let Some(casting) = self.casting.borrow_mut().as_mut() {
            casting.connected = true;
        }
        self.sync_cast_ui();
        self.refresh_stats();

        if restart {
            self.cast_current(position, playing, recorded);
        } else {
            if let Some(wanted) = wanted {
                session.set_playing(wanted);
            }
            if let Some(at) = seek {
                session.seek(at);
            }
        }
        let volume = self.casting.borrow().as_ref().and_then(|c| c.volume);
        if let Some(volume) = volume.filter(|_| volume_set_at.is_some()) {
            session.set_volume(volume);
        }
    }

    // tries one rejoin against the receiver's running app session after a drop
    fn cast_lost(self: &Rc<Self>, session: CastSession) {
        let device = self.casting.borrow().as_ref().map(|c| c.device.clone());
        let Some(device) = device else {
            self.cast_ended(true);
            return;
        };
        let rejoin = {
            let mut link = self.cast_link.borrow_mut();
            if let Some(link) = link.as_mut()
                && link
                    .rejoined_at
                    .is_none_or(|at| at.elapsed() > REJOIN_GRACE)
            {
                let had_loading = if let Some(loading) = link.loading.take() {
                    loading.abort();
                    true
                } else {
                    false
                };
                link.rejoin_restart |= had_loading || link.expecting.is_some();
                if let Some(syncing) = link.syncing.take() {
                    syncing.abort();
                }
                link.resync = false;
                // only a volume set from here on needs resending to the rejoined session
                link.volume_set_at = None;
                true
            } else {
                false
            }
        };
        if !rejoin {
            self.cast_ended(true);
            return;
        }
        if let Some(casting) = self.casting.borrow_mut().as_mut() {
            casting.connected = false;
        }
        self.sync_cast_ui();
        let app_session = session.app_session();
        self.spawn_cast_opening(
            async move {
                match app_session {
                    Some(id) => CastSession::open(&device, Some(id)).await.ok(),
                    None => None,
                }
            },
            |rejoined| {
                if let Some((session, _)) = rejoined {
                    session.close(true);
                }
            },
            |app, rejoined| {
                let Some((joined, updates)) = rejoined else {
                    app.cast_ended(true);
                    return;
                };
                let old = app.cast_link.borrow_mut().take();
                match old {
                    Some(old) => app.cast_began(joined, updates, Some(old), false),
                    None => {
                        joined.close(true);
                        app.cast_ended(true);
                    }
                }
            },
        );
    }

    // loads or jumps to `track` on the receiver while reusing fresh resolved URLs
    pub(super) fn cast_start(self: &Rc<Self>, track: Track, position: f64, playing: bool) {
        if !self.is_casting() {
            return;
        }
        let (at, entry, account) = {
            let state = self.state.borrow();
            let (Some(at), Some(entry)) = (state.queue.current_index(), state.queue.current_uid())
            else {
                return;
            };
            (at, entry, state.account)
        };
        let generation = self.reset_cast_playback_track(&track, position, playing);
        self.show_loading(true);

        let connected = self.is_cast_connected();
        let ready = {
            let mut link = self.cast_link.borrow_mut();
            let Some(link) = link.as_mut() else {
                return;
            };
            link.abort_work();
            link.resync = false;
            link.rejoin_restart = false;
            link.expecting = Some(entry);
            link.seek = None;
            link.seeked = None;
            let was_idle = link.state == CastMediaState::Idle;
            let confirmed = link.confirmed;
            link.hold(position, CastMediaState::Idle);
            prune_skipped(&mut link.skipped, &self.state.borrow().queue);
            connected.then(|| {
                let mut pool = Vec::with_capacity(link.spare.len() + link.sent.len());
                pool.extend(link.spare.iter().cloned());
                pool.extend(link.sent.iter().cloned());
                // skip jump when idle or restarting the confirmed entry because receivers don't guarantee a restart
                let target = if was_idle || confirmed == Some(entry) {
                    None
                } else {
                    link.sent
                        .iter()
                        .position(|s| s.entry == entry && s.reusable(&track.id))
                };
                (link.session.clone(), pool, target, link.sent.len())
            })
        };
        if !playing {
            self.report_playback_at(position);
        }
        let Some((session, pool, target, held)) = ready else {
            return;
        };

        let reuse = |want_entry: u64, video: &str| -> Option<Sent> {
            pool.iter()
                .rev()
                .find(|s| s.entry == want_entry && s.reusable(video))
                .cloned()
        };
        let reused = reuse(entry, &track.id);
        let wanted = self.cast_wanted(at);
        let mut following = Vec::new();
        for (want_entry, want_track) in wanted {
            let picked = self.with_picked_version(want_track);
            if let Some(found) = reuse(want_entry, &picked.id) {
                following.push(found);
            } else {
                break;
            }
        }

        let session_id = session.id();
        if let Some(first) = reused {
            if let Some(target) = target.filter(|_| playing) {
                let ask_session = session.clone();
                self.spawn_cast_loading(
                    session_id,
                    generation,
                    account,
                    async move { ask_session.item_ids().await },
                    move |app, ids| {
                        let at = app
                            .cast_link
                            .borrow()
                            .as_ref()
                            .and_then(|l| l.seek)
                            .unwrap_or(position);
                        if let Some(ids) = ids
                            && ids.len() == held
                            && app.ui().global::<ApiGlobal>().get_is_playing()
                            && session.jump(ids[target], at)
                        {
                            if let Some(link) = app.cast_link.borrow_mut().as_mut() {
                                link.seek = None;
                                link.arm_expect(Rc::downgrade(&app), entry);
                            }
                            return;
                        }
                        app.cast_load_items(session_id, first, following, position);
                    },
                );
                return;
            }
            self.cast_load_items(session_id, first, following, position);
            return;
        }

        let resolve = self.cast_resolve_item(track.clone());
        self.spawn_cast_loading(
            session_id,
            generation,
            account,
            resolve,
            move |app, resolved| match resolved {
                Ok(item) => {
                    let first = Sent::new(entry, track.id, item);
                    app.cast_load_items(session_id, first, following, position);
                }
                Err(err) => {
                    if let Some(link) = app.cast_link.borrow_mut().as_mut()
                        && link.session.id() == session_id
                    {
                        link.expecting = None;
                        link.seek = None;
                    }
                    // pause the receiver so the previous song doesn't play on under this song's title
                    session.set_playing(false);
                    app.show_loading(false);
                    app.playback_failed(&track.title, &err);
                }
            },
        );
    }

    fn cast_load_items(
        self: &Rc<Self>,
        session_id: u64,
        first: Sent,
        following: Vec<Sent>,
        position: f64,
    ) {
        let entry = first.entry;
        let mut items = Vec::with_capacity(1 + following.len());
        items.push(first);
        items.extend(following);
        let cast_items: Vec<CastItem> = items.iter().map(|s| s.item.clone()).collect();
        let playing = self.ui().global::<ApiGlobal>().get_is_playing();
        let (session, position) = {
            let mut link = self.cast_link.borrow_mut();
            let Some(link) = link.as_mut().filter(|l| l.session.id() == session_id) else {
                return;
            };
            link.sent = items;
            link.spare.clear();
            link.arm_expect(Rc::downgrade(self), entry);
            (link.session.clone(), link.seek.take().unwrap_or(position))
        };
        session.load(cast_items, position, playing);
    }

    // clears a load the receiver never confirmed so sync, pause and the spinner aren't stuck
    fn cast_expect_timed_out(&self, session_id: u64, entry: u64) {
        {
            let mut link = self.cast_link.borrow_mut();
            let Some(link) = link.as_mut().filter(|l| {
                l.session.id() == session_id && l.expecting == Some(entry) && l.loading.is_none()
            }) else {
                return;
            };
            link.expecting = None;
            link.seek = None;
        }
        log::warn!("the Cast device never confirmed the song it was sent");
        self.show_loading(false);
    }

    pub(super) fn cast_set_paused(self: &Rc<Self>, paused: bool) {
        let connected = self.is_cast_connected();
        let (action, session, pos, was_playing) = {
            let mut link = self.cast_link.borrow_mut();
            let Some(link) = link.as_mut() else {
                return;
            };
            let action = plan_cast_pause(
                paused,
                connected,
                link.state,
                link.loading.is_some(),
                link.expecting.is_some(),
            );
            match action {
                CastPauseAction::ReplayFromIdle | CastPauseAction::AlreadyIdle => {
                    (action, None, 0.0, false)
                }
                CastPauseAction::Apply {
                    hold_state,
                    send_playing,
                    remember_wanted,
                } => {
                    let pos = link.now();
                    let was_playing = link.state == CastMediaState::Playing;
                    if let Some(next_state) = hold_state {
                        link.hold(pos, next_state);
                    }
                    if remember_wanted {
                        link.wanted = Some(!paused);
                    }
                    let session = send_playing.then(|| link.session.clone());
                    (action, session, pos, was_playing)
                }
            }
        };
        match action {
            CastPauseAction::ReplayFromIdle => {
                self.cast_current(self.resume_position(), true, false);
                return;
            }
            CastPauseAction::AlreadyIdle => {
                self.show_playing(false);
                return;
            }
            CastPauseAction::Apply { .. } => {}
        }
        if paused && was_playing {
            self.listened(pos);
        }
        self.show_playing(!paused);
        if let Some(session) = session {
            session.set_playing(!paused);
        }
        self.scrobble_paused(paused);
        self.report_playback_at(pos);
        if paused {
            self.flush_stopped();
        } else if !self.motion_busy() {
            self.refresh_motion();
        }
        self.refresh_stats();
    }

    pub(super) fn cast_seek(self: &Rc<Self>, secs: f64) {
        let duration = self.state.borrow().playback.duration;
        let target = clamped_seek(secs, duration);
        let connected = self.is_cast_connected();
        let (session, parked, deferred) = {
            let mut link = self.cast_link.borrow_mut();
            let Some(link) = link.as_mut() else {
                return;
            };
            let in_flight = !link.settled();
            let parked = link.state == CastMediaState::Idle && !in_flight;
            // a rejoin replays it, as the old session is gone
            let deferred = in_flight || !connected;
            if !parked {
                if deferred {
                    link.seek = Some(target);
                } else {
                    link.seeked = Some((Instant::now(), target));
                }
            }
            link.hold(target, link.state);
            (link.session.clone(), parked, deferred)
        };
        if parked {
            let mut state = self.state.borrow_mut();
            if let Some(id) = state.queue.current().map(|t| t.id.clone()) {
                state.playback.resume = Some((id, target));
            }
        } else if !deferred {
            session.seek(target);
        }
        if self.is_paused() {
            self.sought_while_paused(target);
        }
        if self.is_casting_playing() {
            self.wake_tick();
        }
        self.ui().set_np_position(target as f32);
        self.show_lyric_line(target);
        self.update_active_chapter(target);
        self.sync_mini();
        self.report_playback_at(target);
    }

    // halts playback on the receiver without dropping the Cast connection
    pub(super) fn cast_stop_playback(&self) {
        let connected = self.is_cast_connected();
        let pause = {
            let mut link = self.cast_link.borrow_mut();
            let Some(link) = link.as_mut() else {
                return;
            };
            let was_active = link.state != CastMediaState::Idle;
            let pos = link.now();
            link.abort_work();
            link.resync = false;
            link.expecting = None;
            link.seek = None;
            link.seeked = None;
            // a rejoin that lands later must not carry on playing
            link.wanted = (!connected).then_some(false);
            link.hold(pos, CastMediaState::Idle);
            (was_active && connected).then(|| link.session.clone())
        };
        if let Some(session) = pause {
            session.set_playing(false);
        }
    }

    // parks Cast in idle for end-of-song sleep while keeping resolved items reusable
    pub(super) fn cast_park_idle(&self, position: f64) {
        let mut link = self.cast_link.borrow_mut();
        let Some(link) = link.as_mut() else {
            return;
        };
        link.abort_work();
        link.resync = false;
        link.expecting = None;
        link.seek = None;
        link.seeked = None;
        link.confirmed = None;
        link.wanted = None;
        let old = std::mem::take(&mut link.sent);
        link.spare.extend(old);
        link.hold(position, CastMediaState::Idle);
    }

    fn cast_ended(self: &Rc<Self>, lost: bool) {
        *self.casting.borrow_mut() = None;
        self.sync_cast_ui();
        let Some(mut link) = self.cast_link.borrow_mut().take() else {
            return;
        };
        let pos = link.now();
        let was_playing = link.state == CastMediaState::Playing;
        link.abort_work();
        if was_playing {
            self.listened(pos);
        }
        let recorded = self.play_already_recorded();
        let (volume, muted) = {
            let mut state = self.state.borrow_mut();
            let current = state.queue.current().map(|t| t.id.clone());
            state.playback.handed_back = current.clone().filter(|_| recorded);
            if let Some(id) = current {
                state.playback.resume = Some((id, pos));
            }
            state.playback.started = false;
            (state.settings.volume, state.settings.muted)
        };
        let ui = self.ui();
        ui.set_volume(volume);
        ui.set_muted(muted);
        self.show_loading(false);
        ui.set_np_position(pos as f32);
        self.show_playing(false);
        self.show_lyric_line(pos);
        self.update_active_chapter(pos);
        self.scrobble_paused(true);
        self.report_playback_at(pos);
        self.flush_stopped();
        self.refresh_stats();
        if lost {
            self.toast(tr!("Lost the Cast device, so the song is paused here."));
        }
    }

    fn cast_updated(self: &Rc<Self>, update: CastUpdate) {
        match update {
            CastUpdate::Volume(volume) => {
                let settled = self
                    .cast_link
                    .borrow()
                    .as_ref()
                    .and_then(|link| link.volume_set_at)
                    .is_none_or(|at| at.elapsed() > VOLUME_SETTLE);
                if !settled {
                    return;
                }
                let changed = {
                    let mut casting = self.casting.borrow_mut();
                    let Some(casting) = casting.as_mut() else {
                        return;
                    };
                    if casting.volume == Some(volume) {
                        false
                    } else {
                        casting.volume = Some(volume);
                        true
                    }
                };
                if changed {
                    let ui = self.ui();
                    let level = volume.level as f32;
                    ui.set_volume(level);
                    ui.set_muted(volume.muted);
                    self.sync_mini_volume(level, volume.muted);
                }
            }
            CastUpdate::Media(status) => self.cast_media_changed(status),
            CastUpdate::Cleared => self.cast_cleared(),
            // receiver items shifted under a jump, so reload the song cleanly instead
            CastUpdate::Failed { jump: true } => {
                let reload = self
                    .cast_link
                    .borrow()
                    .as_ref()
                    .is_some_and(|link| link.loading.is_none() && link.expecting.is_some());
                if reload {
                    self.cast_reload();
                }
            }
            CastUpdate::Failed { jump: false } => self.cast_failed(),
        }
    }

    // the receiver stopped by itself (remote, other sender, end), so count what was heard
    fn flush_cast_stopped_listening(
        self: &Rc<Self>,
        pos: f64,
        was_playing: bool,
        was_ui_playing: bool,
    ) {
        if was_playing {
            self.listened(pos);
        }
        if was_playing || was_ui_playing {
            self.flush_stopped();
        }
    }

    // parks Cast in idle when the receiver clears its media session while preserving resume position
    fn cast_cleared(self: &Rc<Self>) {
        let duration = self.state.borrow().playback.duration;
        let (pos, prev_state) = {
            let mut link = self.cast_link.borrow_mut();
            let Some(link) = link.as_mut() else {
                return;
            };
            // a clear while a new load is in flight is the old song going away
            if !link.settled() {
                return;
            }
            let prev_state = link.state;
            let pos = clamped_position(link.now(), duration);
            if let Some(syncing) = link.syncing.take() {
                syncing.abort();
            }
            link.resync = false;
            link.confirmed = None;
            let old = std::mem::take(&mut link.sent);
            link.spare.extend(old);
            link.hold(pos, CastMediaState::Idle);
            (pos, prev_state)
        };
        // an already-idle receiver clearing mustn't overwrite a restored place with 0
        let store_resume = prev_state != CastMediaState::Idle || pos > 0.0;
        {
            let mut state = self.state.borrow_mut();
            if store_resume && let Some(id) = state.queue.current().map(|t| t.id.clone()) {
                state.playback.resume = Some((id, pos));
            }
            state.playback.started = false;
        }
        let shown_pos = if store_resume {
            pos
        } else {
            self.resume_position()
        };
        let ui = self.ui();
        let was_ui_playing = ui.global::<ApiGlobal>().get_is_playing();
        self.show_loading(false);
        ui.set_np_position(shown_pos as f32);
        self.show_lyric_line(shown_pos);
        self.update_active_chapter(shown_pos);
        if was_ui_playing {
            self.show_playing(false);
            self.scrobble_paused(true);
        } else {
            self.sync_mini();
        }
        let was_playing = prev_state == CastMediaState::Playing;
        self.flush_cast_stopped_listening(pos, was_playing, was_ui_playing);
        self.report_playback_at(shown_pos);
        self.refresh_stats();
    }

    fn cast_media_changed(self: &Rc<Self>, status: CastMediaStatus) {
        let current_entry = self.state.borrow().queue.current_uid();
        let (playing_entry, prev_pos, prev_state, seek, position) = {
            let mut link = self.cast_link.borrow_mut();
            let Some(link) = link.as_mut() else {
                return;
            };
            if link.loading.is_some() {
                return;
            }
            let playing = link
                .sent
                .iter()
                .find(|s| s.item.is_current(&status))
                .map(|s| s.entry);
            let failed = status.state == CastMediaState::Idle
                && status.idle_reason == Some(CastIdleReason::Error);
            let mut seek = None;
            if let Some(expecting) = link.expecting {
                // ignore late messages from the previous track; unnamed errors belong to the new one
                if playing != Some(expecting) && !(failed && playing.is_none()) {
                    return;
                }
                link.expecting = None;
                seek = link.seek.take().filter(|_| !failed);
            }
            let prev_state = link.state;
            let prev_pos = link.now();
            let mut position = status.position;
            if let Some(at) = seek {
                link.seeked = Some((Instant::now(), at));
                position = at;
            } else if let Some((at, target)) = link.seeked {
                // a status naming no item counts as this song
                let this_song = playing.is_none_or(|e| Some(e) == current_entry);
                if this_song && holds_seek(target, at.elapsed(), position) {
                    position = prev_pos;
                } else {
                    link.seeked = None;
                }
            }
            link.hold(position, status.state);
            if let Some(entry) = playing {
                link.confirmed = Some(entry);
            }
            let seek = seek.map(|at| (link.session.clone(), at));
            (playing, prev_pos, prev_state, seek, position)
        };
        if let Some((session, at)) = seek {
            session.seek(at);
        }

        if let Some(entry) = playing_entry
            && Some(entry) != current_entry
        {
            let follow_playing = matches!(
                status.state,
                CastMediaState::Playing | CastMediaState::Buffering
            );
            if !self.follow_cast(entry, status.position, prev_pos, follow_playing) {
                return;
            }
        }

        let finished_last = {
            let current = self.state.borrow().queue.current_uid();
            let last_sent = self
                .cast_link
                .borrow()
                .as_ref()
                .and_then(|link| link.sent.last().map(|s| s.entry));
            is_finished_last(status.state, status.idle_reason, last_sent, current)
        };

        let ui = self.ui();
        let buffering = status.state == CastMediaState::Buffering;
        if ui.get_np_loading() != buffering {
            self.show_loading(buffering);
        }
        let was_ui_playing = ui.global::<ApiGlobal>().get_is_playing();
        match status.state {
            CastMediaState::Playing => {
                let should_record = {
                    let playback = &mut self.state.borrow_mut().playback;
                    playback.failures = 0;
                    playback.started = true;
                    let unrecorded = playback.play_recorded != Some(playback.generation);
                    if unrecorded {
                        playback.play_recorded = Some(playback.generation);
                    }
                    unrecorded
                };
                if should_record {
                    self.record_play();
                } else {
                    self.scrobble_paused(false);
                }
                if !was_ui_playing {
                    self.show_playing(true);
                }
                if should_record || prev_state != CastMediaState::Playing {
                    self.load_replays();
                    self.resume_motion();
                    self.wake_tick();
                }
            }
            CastMediaState::Buffering => {
                if !was_ui_playing {
                    self.show_playing(true);
                }
            }
            CastMediaState::Paused => {
                let pos = clamped_position(position, self.state.borrow().playback.duration);
                ui.set_np_position(pos as f32);
                self.show_lyric_line(pos);
                self.update_active_chapter(pos);
                if was_ui_playing {
                    self.show_playing(false);
                    self.scrobble_paused(true);
                } else {
                    self.sync_mini();
                }
                self.flush_cast_stopped_listening(
                    pos,
                    prev_state == CastMediaState::Playing,
                    was_ui_playing,
                );
            }
            CastMediaState::Idle => match status.idle_reason {
                Some(CastIdleReason::Finished) if finished_last => {
                    // fall back to prev_pos when the receiver resets currentTime to 0 on finish
                    let end_pos = if status.position > 0.0 {
                        status.position
                    } else {
                        clamped_position(prev_pos, self.state.borrow().playback.duration)
                    };
                    self.listened(end_pos);
                    self.state.borrow_mut().playback.failures = 0;
                    self.mark_ended();
                    if self.sleep_at_end() {
                        self.refresh_stats();
                    } else {
                        self.next(false);
                    }
                    return;
                }
                Some(CastIdleReason::Error) => {
                    self.cast_failed();
                    return;
                }
                Some(CastIdleReason::Cancelled | CastIdleReason::Interrupted) | None => {
                    if was_ui_playing {
                        self.show_playing(false);
                        self.scrobble_paused(true);
                    }
                    let stop_pos =
                        clamped_position(prev_pos, self.state.borrow().playback.duration);
                    self.flush_cast_stopped_listening(
                        stop_pos,
                        prev_state == CastMediaState::Playing,
                        was_ui_playing,
                    );
                }
                Some(CastIdleReason::Finished) => {}
            },
        }
        self.report_playback_at(position);
        self.cast_sync();
    }

    // deduplicates LOAD_FAILED and IDLE/ERROR so one track only fails once
    fn cast_failed(self: &Rc<Self>) {
        let current_entry = self.state.borrow().queue.current_uid();
        let marked = {
            let mut link = self.cast_link.borrow_mut();
            let Some(link) = link.as_mut() else {
                return;
            };
            if link.loading.is_some() {
                return;
            }
            let Some(entry) = current_entry else {
                return;
            };
            let Some(item) = link.sent.iter_mut().find(|s| s.entry == entry) else {
                return;
            };
            if item.failed {
                return;
            }
            item.failed = true;
            link.expecting = None;
            true
        };
        if !marked {
            return;
        }
        self.show_loading(false);
        let title = self
            .state
            .borrow()
            .queue
            .current()
            .map(|t| t.title.clone())
            .unwrap_or_default();
        self.playback_failed(&title, tr!("The Cast device couldn't play it."));
    }

    // follows a receiver auto-advance; false when it moved into an entry gone from the queue,
    // so the queue's own next song was started instead
    fn follow_cast(
        self: &Rc<Self>,
        entry: u64,
        position: f64,
        prev_pos: f64,
        playing: bool,
    ) -> bool {
        let index = self.state.borrow().queue.find_uid(entry);
        let outgoing_pos = clamped_position(prev_pos, self.state.borrow().playback.duration);
        self.listened(outgoing_pos);
        self.mark_ended();
        let shown = index.and_then(|index| self.state.borrow_mut().queue.jump(index).cloned());
        let Some(shown) = shown else {
            self.next(false);
            return false;
        };
        let shown = self.with_picked_version(shown);
        self.sleep_song_finished();
        self.cancel_now_playing_scrobble();
        self.reset_cast_playback_track(&shown, position, playing);
        true
    }

    fn cast_wanted(&self, at: usize) -> Vec<(u64, Track)> {
        let link = self.cast_link.borrow();
        let Some(link) = link.as_ref() else {
            return Vec::new();
        };
        let state = self.state.borrow();
        wanted_entries(&state.queue, at, state.sleep, &link.skipped)
    }

    pub(super) fn cast_sync(self: &Rc<Self>) {
        if !self.is_cast_connected() {
            return;
        }
        let (at, current_entry, account) = {
            let state = self.state.borrow();
            let Some((at, entry)) = state.queue.current_index().zip(state.queue.current_uid())
            else {
                return;
            };
            (at, entry, state.account)
        };
        let (session, playing, held, raw_wanted) = {
            let mut link = self.cast_link.borrow_mut();
            let Some(link) = link.as_mut() else {
                return;
            };
            if !link.settled() || link.state == CastMediaState::Idle {
                return;
            }
            if link.syncing.is_some() {
                link.resync = true;
                return;
            }
            let Some(playing) = link.sent.iter().position(|s| s.entry == current_entry) else {
                return;
            };
            let wanted = {
                let state = self.state.borrow();
                prune_skipped(&mut link.skipped, &state.queue);
                wanted_entries(&state.queue, at, state.sleep, &link.skipped)
            };
            (
                link.session.clone(),
                playing,
                link.sent[playing + 1..].to_vec(),
                wanted,
            )
        };

        let wanted: Vec<(u64, Track)> = raw_wanted
            .into_iter()
            .map(|(uid, track)| (uid, self.with_picked_version(track)))
            .collect();
        // an item whose URL is near expiry counts as stale, so a long pause can't strand it
        let kept = held
            .iter()
            .zip(&wanted)
            .take_while(|(h, (entry, track))| h.entry == *entry && h.reusable(&track.id))
            .count();
        let stale = &held[kept..];
        let missing = &wanted[kept..];
        let trim = playing.saturating_sub(CAST_BEHIND);
        if trim == 0 && stale.is_empty() && missing.is_empty() {
            return;
        }

        let mut pending = Vec::with_capacity(missing.len());
        for (want_entry, track) in missing {
            let reused = stale
                .iter()
                .rev()
                .find(|s| s.entry == *want_entry && s.reusable(&track.id))
                .cloned();
            if let Some(sent) = reused {
                pending.push(SyncPlan::Reused(sent));
            } else {
                let video = track.id.clone();
                let title = track.title.clone();
                let future = self.cast_resolve_item(track.clone());
                pending.push(SyncPlan::Resolve {
                    entry: *want_entry,
                    video,
                    title,
                    future,
                });
            }
        }

        let session_id = session.id();
        let keep = playing + 1 + kept;
        let dropping = !stale.is_empty();
        let need_ids = dropping || trim > 0;
        let ask_session = session.clone();
        let task = self.rt.spawn(async move {
            let ((items, failed), item_ids) = tokio::join!(resolve_sync_steps(pending), async {
                if need_ids {
                    ask_session.item_ids().await
                } else {
                    None
                }
            });
            (items, failed, item_ids)
        });
        let abort = task.abort_handle();
        let task_id = abort.id();
        if let Some(link) = self.cast_link.borrow_mut().as_mut()
            && link.session.id() == session_id
        {
            link.syncing = Some(abort);
        } else {
            abort.abort();
            return;
        }
        let app = Rc::downgrade(self);
        let _ = slint::spawn_local(async move {
            let Ok((items, failed, item_ids)) = task.await else {
                return;
            };
            let Some(app) = app.upgrade() else {
                return;
            };
            if !app.cast_sync_valid(session_id, task_id, account) {
                return;
            }
            let had_failed = !failed.is_empty();
            for (entry, title, err) in failed {
                if let Some(link) = app.cast_link.borrow_mut().as_mut()
                    && link.session.id() == session_id
                {
                    link.skipped.insert(entry);
                }
                app.toast(tr!(
                    "Skipped \u{201c}{}\u{201d} on the Cast device: {}",
                    title,
                    toast_reason(&err)
                ));
            }
            if had_failed
                && let Some(link) = app.cast_link.borrow_mut().as_mut()
                && link.session.id() == session_id
            {
                link.resync = true;
            }
            if need_ids {
                let current_entry = app.state.borrow().queue.current_uid();
                let plan = {
                    let link = app.cast_link.borrow();
                    let Some(link) = link.as_ref().filter(|l| l.session.id() == session_id) else {
                        return;
                    };
                    let cur_pos = link
                        .sent
                        .iter()
                        .position(|s| Some(s.entry) == current_entry);
                    plan_sync_remove(
                        item_ids.as_deref(),
                        link.sent.len(),
                        cur_pos,
                        trim,
                        keep,
                        dropping,
                    )
                };
                match plan {
                    SyncRemovePlan::Remove(drop_ids) => {
                        if !session.remove(drop_ids) {
                            app.cast_sync_reload(session_id);
                            return;
                        }
                        if let Some(link) = app.cast_link.borrow_mut().as_mut()
                            && link.session.id() == session_id
                        {
                            if dropping {
                                link.sent.truncate(keep);
                            }
                            if trim > 0 {
                                link.sent.drain(..trim);
                            }
                        } else {
                            return;
                        }
                    }
                    SyncRemovePlan::Resync => {
                        if let Some(link) = app.cast_link.borrow_mut().as_mut()
                            && link.session.id() == session_id
                        {
                            link.resync = true;
                        }
                        app.cast_synced();
                        return;
                    }
                    SyncRemovePlan::Reload => {
                        app.cast_sync_reload(session_id);
                        return;
                    }
                    SyncRemovePlan::Skip => {}
                }
            }
            if !items.is_empty() {
                let cast_items: Vec<CastItem> = items.iter().map(|s| s.item.clone()).collect();
                if !session.append(cast_items) {
                    app.cast_sync_reload(session_id);
                    return;
                }
                if let Some(link) = app.cast_link.borrow_mut().as_mut()
                    && link.session.id() == session_id
                {
                    link.sent.extend(items);
                } else {
                    return;
                }
            }
            app.cast_synced();
        });
    }

    fn cast_sync_reload(self: &Rc<Self>, session_id: u64) {
        if let Some(link) = self.cast_link.borrow_mut().as_mut()
            && link.session.id() == session_id
        {
            link.syncing = None;
        }
        self.cast_reload();
    }

    fn cast_synced(self: &Rc<Self>) {
        let again = {
            let mut link = self.cast_link.borrow_mut();
            let Some(link) = link.as_mut() else {
                return;
            };
            link.syncing = None;
            std::mem::take(&mut link.resync)
        };
        if again {
            self.cast_sync();
        }
    }

    // loads the same song again where it is, as the same play
    fn cast_reload(self: &Rc<Self>) {
        let playing = self.ui().global::<ApiGlobal>().get_is_playing();
        let recorded = self.play_already_recorded();
        self.cast_current(self.cast_position(), playing, recorded);
    }

    fn play_already_recorded(&self) -> bool {
        let playback = &self.state.borrow().playback;
        playback.started || playback.play_recorded == Some(playback.generation)
    }

    // casts the queue's current song; `carry` keeps an already-recorded play from counting twice
    fn cast_current(self: &Rc<Self>, position: f64, playing: bool, carry: bool) {
        let track = self.state.borrow().queue.current().cloned();
        let Some(track) = track else {
            return;
        };
        let track = self.with_picked_version(track);
        let old_gen = self.state.borrow().playback.generation;
        self.cast_start(track, position, playing);
        if carry {
            self.carry_play(old_gen);
        }
    }

    // aborts in-flight Cast resolves/syncs and drops stale account items on account switch
    pub(in crate::app) fn cast_account_changed(self: &Rc<Self>) {
        let was_loading = {
            let mut link = self.cast_link.borrow_mut();
            let Some(link) = link.as_mut() else {
                return;
            };
            let was_loading = link.loading.is_some();
            link.abort_work();
            link.resync = false;
            link.spare.clear();
            link.skipped.clear();
            was_loading
        };
        if was_loading {
            self.cast_reload();
        } else {
            self.cast_sync();
        }
    }

    fn sync_cast_ui(&self) {
        let (active, connected, device_name) = match self.casting.borrow().as_ref() {
            Some(c) => (
                true,
                c.connected,
                SharedString::from(c.device.name.as_str()),
            ),
            None => (false, false, SharedString::new()),
        };
        let ui = self.ui();
        let cast = ui.global::<CastState>();
        cast.set_active(active);
        cast.set_connected(connected);
        cast.set_device_name(device_name);
        if cast.get_open() {
            self.sync_cast_devices();
        }
    }

    fn sync_cast_devices(&self) {
        let ui = self.ui();
        let cast = ui.global::<CastState>();
        if !cast.get_open() {
            return;
        }
        let items = {
            let devices = self.cast_devices.borrow();
            if devices.is_empty() {
                None
            } else {
                let casting = self.casting.borrow();
                let active_id = casting.as_ref().map(|c| c.device.id.as_str());
                Some(cast_device_items(&devices, active_id))
            }
        };
        let model = items.map_or_else(ModelRc::default, |rows| ModelRc::new(VecModel::from(rows)));
        cast.set_devices(model);
    }

    fn is_cast_browse(&self, id: tokio::task::Id) -> bool {
        let handle = self.cast_browse.take();
        let matches = handle.as_ref().is_some_and(|h| h.id() == id);
        self.cast_browse.set(handle);
        matches
    }

    pub(in crate::app) fn open_cast_picker(self: &Rc<Self>) {
        if let Some(old) = self.cast_browse.take() {
            old.abort();
        }
        self.cast_devices.borrow_mut().clear();
        self.ui().global::<CastState>().set_open(true);
        self.sync_cast_ui();

        let (tx, mut rx) = watch::channel::<Vec<CastDevice>>(Vec::new());
        let browse = {
            let _enter = self.rt.enter();
            crate::cast::browse(move |devices| {
                let _ = tx.send(devices);
            })
        };
        let browse_id = browse.id();
        self.cast_browse.set(Some(browse));

        let weak = Rc::downgrade(self);
        let _ = slint::spawn_local(async move {
            while rx.changed().await.is_ok() {
                let Some(app) = weak.upgrade() else {
                    break;
                };
                if !app.is_cast_browse(browse_id) {
                    break;
                }
                app.cast_devices
                    .borrow_mut()
                    .clone_from(&rx.borrow_and_update());
                app.sync_cast_devices();
            }
        });
    }

    pub(crate) fn close_cast_picker(&self) {
        if let Some(browse) = self.cast_browse.take() {
            browse.abort();
        }
        let mut devices = self.cast_devices.borrow_mut();
        devices.clear();
        devices.shrink_to_fit();
        drop(devices);
        let ui = self.ui();
        let cast = ui.global::<CastState>();
        cast.set_open(false);
        cast.set_devices(ModelRc::default());
    }

    pub(in crate::app) fn pick_cast_device(self: &Rc<Self>, id: &str) {
        let picked = {
            let devices = self.cast_devices.borrow();
            let casting = self.casting.borrow();
            device_to_pick(&devices, casting.as_ref(), id)
        };
        self.close_cast_picker();
        if let Some(device) = picked {
            self.start_casting(device);
        }
    }

    // disconnects gracefully on exit without stopping whatever plays on the TV
    pub(in crate::app) fn shutdown_cast(&self) {
        self.close_cast_picker();
        if let Some(opening) = self.cast_opening.take() {
            opening.abort();
        }
        *self.casting.borrow_mut() = None;
        self.sync_cast_ui();
        if let Some(mut link) = self.cast_link.borrow_mut().take() {
            link.abort_work();
            link.session.close(false);
        }
    }

    fn cast_resolve_item(
        &self,
        track: Track,
    ) -> impl Future<Output = Result<CastItem, String>> + Send + use<> {
        // uploads only play through the signed-in web client, which a receiver can't be
        let local = track.is_local() || track.upload || !crate::api::is_video_id(&track.id);
        let resolve = (!local).then(|| self.cast_resolve_future(&track));
        async move {
            let Some(resolve) = resolve else {
                return Err(uncastable());
            };
            let stream = resolve.await.map_err(|e| e.message)?;
            CastItem::new(&track, &stream).ok_or_else(uncastable)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::streams::ResolvedStream;

    fn track(id: &str) -> Track {
        Track {
            id: id.into(),
            title: format!("Song {id}"),
            duration: Some(180),
            ..Default::default()
        }
    }

    fn sample_sent(entry: u64, video: &str, resolved: Instant) -> Sent {
        let t = track(video);
        let stream = ResolvedStream {
            url: "https://rr1---sn-x.googlevideo.com/videoplayback?id=1".into(),
            codec: "Opus".into(),
            ..Default::default()
        };
        let item = CastItem::new(&t, &stream).expect("valid cast item");
        Sent {
            entry,
            video: video.into(),
            item,
            resolved,
            failed: false,
        }
    }

    #[test]
    fn cast_clock_advances_while_playing_and_freezes_otherwise() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(12) + Duration::from_millis(500);
        assert_eq!(clock_position(CastMediaState::Playing, 30.0, t0, t1), 42.5);
        assert_eq!(clock_position(CastMediaState::Paused, 30.0, t0, t1), 30.0);
        assert_eq!(clock_position(CastMediaState::Idle, 30.0, t0, t1), 30.0);
        assert_eq!(
            clock_position(CastMediaState::Buffering, 30.0, t0, t1),
            30.0
        );
        assert_eq!(clamped_position(250.0, 180.0), 180.0);
        assert_eq!(clamped_position(-5.0, 180.0), 0.0);
        assert_eq!(clamped_position(42.0, 0.0), 42.0);
        assert_eq!(clamped_position(-1.0, 0.0), 0.0);
    }

    #[test]
    fn sent_reusability_checks_ttl_failure_and_video_id() {
        let t0 = Instant::now();
        let mut sent = sample_sent(1, "aaaaaaaaaaa", t0);
        assert!(sent.reusable_at("aaaaaaaaaaa", t0 + Duration::from_secs(60)));
        assert!(!sent.reusable_at("bbbbbbbbbbb", t0 + Duration::from_secs(60)));
        assert!(!sent.reusable_at("aaaaaaaaaaa", t0 + PREFETCH_FRESH));
        sent.failed = true;
        assert!(!sent.reusable_at("aaaaaaaaaaa", t0 + Duration::from_secs(1)));
    }

    #[test]
    fn cast_wanted_filters_repeat_one_sleep_skipped_and_caps_at_cast_ahead() {
        let mut queue = Queue::with_seed(1);
        queue.set(
            vec![
                track("aaaaaaaaaa1"),
                track("aaaaaaaaaa2"),
                track("aaaaaaaaaa3"),
                track("aaaaaaaaaa4"),
                track("aaaaaaaaaa5"),
                track("aaaaaaaaaa6"),
            ],
            0,
            false,
        );
        let all_after: Vec<(u64, String)> = queue
            .entries_after_with_uid(0)
            .map(|(uid, t)| (uid, t.id.clone()))
            .collect();
        let empty = HashSet::new();

        // caps lookahead strictly at CAST_AHEAD (3)
        let capped = wanted_entries(&queue, 0, None, &empty);
        assert_eq!(capped.len(), CAST_AHEAD);
        assert_eq!(
            capped
                .iter()
                .map(|(uid, t)| (*uid, t.id.clone()))
                .collect::<Vec<_>>(),
            all_after[..3]
        );

        // skipped entries are omitted and replaced by later tracks up to CAST_AHEAD
        let skipped = HashSet::from([all_after[0].0, all_after[2].0]);
        let filtered = wanted_entries(&queue, 0, Some(Sleep::Songs(2)), &skipped);
        assert_eq!(
            filtered
                .iter()
                .map(|(uid, t)| (*uid, t.id.clone()))
                .collect::<Vec<_>>(),
            vec![
                all_after[1].clone(),
                all_after[3].clone(),
                all_after[4].clone(),
            ]
        );

        // repeat-one yields nothing because each play reloads the current song
        queue.repeat = Repeat::One;
        assert!(wanted_entries(&queue, 0, None, &empty).is_empty());

        // end-of-song sleep clears lookahead so the receiver stops after the current track
        queue.repeat = Repeat::Off;
        assert!(wanted_entries(&queue, 0, Some(Sleep::EndOfSong), &empty).is_empty());

        // repeat-all never wraps past the tail of the queue
        queue.repeat = Repeat::All;
        let near_end = wanted_entries(&queue, 4, None, &empty);
        assert_eq!(near_end.len(), 1);
        assert_eq!(near_end[0].1.id, "aaaaaaaaaa6");
        assert!(wanted_entries(&queue, 5, None, &empty).is_empty());
    }

    fn sample_device(id: &str, name: &str) -> CastDevice {
        CastDevice {
            id: id.into(),
            name: name.into(),
            model: None,
            addr: std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 20)),
            port: 8009,
        }
    }

    #[test]
    fn holds_seek_until_the_receiver_takes_it() {
        let soon = Duration::from_millis(500);
        // a stale status far from the target holds
        assert!(holds_seek(90.0, soon, 12.0));
        // one within a second of the target lets go
        assert!(!holds_seek(90.0, soon, 89.4));
        // so does any status once the wait is over
        assert!(!holds_seek(90.0, SEEK_SETTLE, 12.0));
    }

    #[test]
    fn finished_last_matches_only_when_current_equals_last_sent() {
        assert!(is_finished_last(
            CastMediaState::Idle,
            Some(CastIdleReason::Finished),
            Some(9),
            Some(9),
        ));
        assert!(!is_finished_last(
            CastMediaState::Idle,
            Some(CastIdleReason::Finished),
            Some(9),
            Some(8),
        ));
        assert!(!is_finished_last(
            CastMediaState::Idle,
            Some(CastIdleReason::Finished),
            None,
            None,
        ));
        assert!(!is_finished_last(
            CastMediaState::Idle,
            Some(CastIdleReason::Interrupted),
            Some(9),
            Some(9),
        ));
    }

    #[test]
    fn cast_device_items_marks_only_matching_active_device() {
        assert!(cast_device_items(&[], None).is_empty());
        let devices = vec![
            sample_device("k-1", "Kitchen Speaker"),
            sample_device("lr-1", "Living Room TV"),
        ];

        let idle = cast_device_items(&devices, None);
        assert_eq!(idle.len(), 2);
        assert_eq!(idle[0].id.as_str(), "k-1");
        assert_eq!(idle[0].name.as_str(), "Kitchen Speaker");
        assert!(!idle[0].active);
        assert_eq!(idle[1].id.as_str(), "lr-1");
        assert_eq!(idle[1].name.as_str(), "Living Room TV");
        assert!(!idle[1].active);

        let active = cast_device_items(&devices, Some("lr-1"));
        assert!(!active[0].active);
        assert!(active[1].active);

        let unmatched = cast_device_items(&devices, Some("other"));
        assert!(unmatched.iter().all(|item| !item.active));

        let mini = CastDevice {
            model: Some("Google Nest Mini".into()),
            ..sample_device("m-1", "Hall")
        };
        let items = cast_device_items(&[mini], None);
        assert_eq!(items[0].name.as_str(), "Hall · Google Nest Mini");
    }

    #[test]
    fn device_to_pick_skips_active_and_unknown_receivers() {
        let kitchen = sample_device("k-1", "Kitchen Speaker");
        let living = sample_device("lr-1", "Living Room TV");
        let devices = vec![kitchen.clone(), living.clone()];

        assert_eq!(device_to_pick(&devices, None, "k-1"), Some(kitchen.clone()));
        assert_eq!(device_to_pick(&devices, None, "missing"), None);

        let connecting = Casting {
            device: kitchen.clone(),
            connected: false,
            volume: None,
        };
        assert_eq!(device_to_pick(&devices, Some(&connecting), "k-1"), None);
        assert_eq!(
            device_to_pick(&devices, Some(&connecting), "lr-1"),
            Some(living.clone())
        );

        let connected = Casting {
            device: kitchen,
            connected: true,
            volume: None,
        };
        assert_eq!(device_to_pick(&devices, Some(&connected), "k-1"), None);
        assert_eq!(
            device_to_pick(&devices, Some(&connected), "lr-1"),
            Some(living)
        );
    }

    #[test]
    fn plan_sync_remove_handles_trim_drop_resync_and_reload() {
        let ids = [10, 20, 30, 40, 50, 60];
        // trims played entries past CAST_BEHIND and drops stale tail in one pass
        assert_eq!(
            plan_sync_remove(Some(&ids), 6, Some(3), 1, 5, true),
            SyncRemovePlan::Remove(vec![10, 60])
        );
        // trims only already-played head when no trailing items are stale
        assert_eq!(
            plan_sync_remove(Some(&ids), 6, Some(4), 2, 6, false),
            SyncRemovePlan::Remove(vec![10, 20])
        );
        // drops only stale tail when head does not need trimming
        assert_eq!(
            plan_sync_remove(Some(&ids), 6, Some(1), 0, 3, true),
            SyncRemovePlan::Remove(vec![40, 50, 60])
        );
        // resyncs without interrupting playback if the cursor moved into the dropped tail
        assert_eq!(
            plan_sync_remove(Some(&ids), 6, Some(3), 0, 3, true),
            SyncRemovePlan::Resync
        );
        // resyncs if the cursor moved behind the planned trim range
        assert_eq!(
            plan_sync_remove(Some(&ids), 6, Some(1), 2, 6, false),
            SyncRemovePlan::Resync
        );
        // reloads when receiver item count drifted and stale upcoming tracks must be dropped
        assert_eq!(
            plan_sync_remove(Some(&ids[..4]), 6, Some(1), 0, 3, true),
            SyncRemovePlan::Reload
        );
        assert_eq!(
            plan_sync_remove(None, 6, Some(1), 0, 3, true),
            SyncRemovePlan::Reload
        );
        // skips quietly if only old-entry trimming lacked matching ids
        assert_eq!(
            plan_sync_remove(None, 6, Some(4), 2, 6, false),
            SyncRemovePlan::Skip
        );
        assert_eq!(
            plan_sync_remove(Some(&ids), 6, Some(1), 0, 6, false),
            SyncRemovePlan::Skip
        );
    }

    #[test]
    fn prune_skipped_drops_entries_removed_from_queue() {
        let mut queue = Queue::with_seed(1);
        queue.set(
            vec![
                track("aaaaaaaaaa1"),
                track("aaaaaaaaaa2"),
                track("aaaaaaaaaa3"),
            ],
            0,
            false,
        );
        let kept_uid = queue.entries_after_with_uid(0).next().unwrap().0;
        let mut skipped = HashSet::from([kept_uid, 999_999, 888_888]);
        prune_skipped(&mut skipped, &queue);
        assert_eq!(skipped, HashSet::from([kept_uid]));
    }

    #[test]
    fn plan_cast_pause_guards_idle_loading_expecting_and_disconnected_states() {
        // parked idle stays idle on pause and replays on unpause
        assert_eq!(
            plan_cast_pause(true, true, CastMediaState::Idle, false, false),
            CastPauseAction::AlreadyIdle
        );
        assert_eq!(
            plan_cast_pause(true, false, CastMediaState::Idle, false, false),
            CastPauseAction::AlreadyIdle
        );
        assert_eq!(
            plan_cast_pause(false, true, CastMediaState::Idle, false, false),
            CastPauseAction::ReplayFromIdle
        );
        assert_eq!(
            plan_cast_pause(false, false, CastMediaState::Idle, false, false),
            CastPauseAction::ReplayFromIdle
        );

        // while resolving or fetching item ids, never mutate link.state or command the previous track
        assert_eq!(
            plan_cast_pause(false, true, CastMediaState::Idle, true, true),
            CastPauseAction::Apply {
                hold_state: None,
                send_playing: false,
                remember_wanted: false,
            }
        );
        assert_eq!(
            plan_cast_pause(true, true, CastMediaState::Idle, true, true),
            CastPauseAction::Apply {
                hold_state: None,
                send_playing: false,
                remember_wanted: false,
            }
        );

        // while expecting MEDIA_STATUS after load/jump, forward set_playing without flipping link.state out of Idle
        assert_eq!(
            plan_cast_pause(false, true, CastMediaState::Idle, false, true),
            CastPauseAction::Apply {
                hold_state: None,
                send_playing: true,
                remember_wanted: false,
            }
        );
        assert_eq!(
            plan_cast_pause(true, true, CastMediaState::Idle, false, true),
            CastPauseAction::Apply {
                hold_state: None,
                send_playing: true,
                remember_wanted: false,
            }
        );

        // active connected sessions hold the new state and send PLAY/PAUSE immediately
        assert_eq!(
            plan_cast_pause(true, true, CastMediaState::Playing, false, false),
            CastPauseAction::Apply {
                hold_state: Some(CastMediaState::Paused),
                send_playing: true,
                remember_wanted: false,
            }
        );
        assert_eq!(
            plan_cast_pause(false, true, CastMediaState::Paused, false, false),
            CastPauseAction::Apply {
                hold_state: Some(CastMediaState::Playing),
                send_playing: true,
                remember_wanted: false,
            }
        );

        // disconnected sessions only record wanted without advancing local Cast state
        assert_eq!(
            plan_cast_pause(false, false, CastMediaState::Paused, false, false),
            CastPauseAction::Apply {
                hold_state: None,
                send_playing: false,
                remember_wanted: true,
            }
        );
        assert_eq!(
            plan_cast_pause(true, false, CastMediaState::Idle, false, true),
            CastPauseAction::Apply {
                hold_state: None,
                send_playing: false,
                remember_wanted: true,
            }
        );
    }

    #[test]
    fn resolves_cast_sync_steps_in_parallel_preserving_pending_order() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            let in_flight = Arc::new(AtomicUsize::new(0));
            let peak = Arc::new(AtomicUsize::new(0));
            let cast_item = |id: &str| {
                let t = track(id);
                let stream = ResolvedStream {
                    url: format!("https://rr1---sn-x.googlevideo.com/videoplayback?id={id}"),
                    codec: "Opus".into(),
                    ..Default::default()
                };
                CastItem::new(&t, &stream).expect("valid cast item")
            };
            let make_future = |delay_ms: u64, out: Result<CastItem, String>| {
                let in_flight = Arc::clone(&in_flight);
                let peak = Arc::clone(&peak);
                async move {
                    let cur = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(cur, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    out
                }
            };
            let pending = vec![
                SyncPlan::Resolve {
                    entry: 1,
                    video: "v1".into(),
                    title: "One".into(),
                    future: make_future(60, Ok(cast_item("v1"))),
                },
                SyncPlan::Reused(Sent::new(2, "v2".into(), cast_item("v2"))),
                SyncPlan::Resolve {
                    entry: 3,
                    video: "v3".into(),
                    title: "Three".into(),
                    future: make_future(10, Err("403".into())),
                },
                SyncPlan::Resolve {
                    entry: 4,
                    video: "v4".into(),
                    title: "Four".into(),
                    future: make_future(5, Ok(cast_item("v4"))),
                },
                SyncPlan::Resolve {
                    entry: 5,
                    video: "v5".into(),
                    title: "Five".into(),
                    future: make_future(20, Ok(cast_item("v5"))),
                },
                SyncPlan::Resolve {
                    entry: 6,
                    video: "v6".into(),
                    title: "Six".into(),
                    future: make_future(15, Ok(cast_item("v6"))),
                },
            ];

            let (items, failed) = resolve_sync_steps(pending).await;
            let item_entries: Vec<u64> = items.iter().map(|s| s.entry).collect();
            assert_eq!(item_entries, [1, 2, 4, 5, 6]);
            assert_eq!(failed, vec![(3, "Three".into(), "403".into())]);
            assert!(
                peak.load(Ordering::SeqCst) >= 2,
                "runs resolves concurrently"
            );
        });
    }
}
