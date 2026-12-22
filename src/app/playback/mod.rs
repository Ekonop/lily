//! Loading tracks and reacting to the player, with the transport controls in
//! `transport.rs`.

pub(super) mod ahead;
pub(super) mod cast;
pub(super) mod gapless;
pub(super) mod premium_state;
pub(super) mod resolve;
pub(super) mod sleep;
pub(super) mod smart_shuffle;
pub(super) mod soak;
pub(super) mod song_version;
pub(super) mod sponsorblock;
pub(super) mod story;
mod transport;

use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    path::Path,
    rc::Rc,
    sync::PoisonError,
    time::{Duration, Instant, SystemTime},
};

use slint::{ComponentHandle, SharedString, Timer, TimerMode};
use tokio::task::AbortHandle;

use super::{App, State};
use crate::{
    Api as ApiGlobal,
    api::Track,
    audio_cache::AudioCache,
    i18n::tr,
    images,
    platform::network::Online,
    queue::Repeat,
    streams::{ResolvedStream, premium},
};
use premium_state::{PREMIUM_NO, PREMIUM_YES, premium_dry_run};

/// Longer ceiling while waiting on a network resolve so deferred requests don't crowd it.
const INITIAL_DEFERRED_FALLBACK: Duration = Duration::from_millis(800);
/// Tighter ceiling once prefetched, offline, or right after `load_stream` starts playback.
pub(super) const DEFERRED_FALLBACK: Duration = Duration::from_millis(300);
/// Settle delay before prefetching the next track so rapid skips stay quiet.
const PREFETCH_DELAY: Duration = Duration::from_secs(4);
/// Tracks with this much time left or less prefetch straight away for gapless hand-off.
const PREFETCH_NEAR_END_SECS: f64 = 12.0;
/// Autoplay radio starts once past halfway, within 45 s of the end, or 30 s heard if unmeasured.
const AUTOPLAY_END_WINDOW_SECS: f64 = 45.0;
const AUTOPLAY_UNKNOWN_HEARD_SECS: f64 = 30.0;
/// Seconds left by which autoplay stops waiting on a queue edit's Undo, so the radio lands in time.
const AUTOPLAY_HELD_UNTIL: f64 = 15.0;

/// Key in `prefetch_handles` for a video-to-song swap resolve; `\0` never appears in track IDs.
pub(super) fn swap_prefetch_key(video_id: &str, song_id: &str) -> String {
    format!("{video_id}\0{song_id}")
}

/// Splits a `prefetch_handles` key into `(swap_video_id, target_song_id)`.
pub(super) fn parse_prefetch_key(key: &str) -> (Option<&str>, &str) {
    match key.split_once('\0') {
        Some((video_id, song_id)) => (Some(video_id), song_id),
        None => (None, key),
    }
}

/// Removes `key` from `map` only if its handle still matches `id`, guarding Slint callbacks.
pub(super) fn take_matching_handle(
    map: &mut HashMap<String, AbortHandle>,
    key: &str,
    id: Option<tokio::task::Id>,
) -> bool {
    take_matching(map, key, id, |handle| handle).is_some()
}

/// `take_matching_handle` for values that carry their handle, handing the value back.
pub(super) fn take_matching<V>(
    map: &mut HashMap<String, V>,
    key: &str,
    id: Option<tokio::task::Id>,
    handle: impl Fn(&V) -> &AbortHandle,
) -> Option<V> {
    map.get(key).filter(|v| Some(handle(v).id()) == id)?;
    map.remove(key)
}

fn prefetch_delay(position: f64, duration: f64) -> Duration {
    if duration > 0.0 && duration - position <= PREFETCH_NEAR_END_SECS {
        Duration::ZERO
    } else {
        PREFETCH_DELAY
    }
}

/// Past half the track, within 45 s of its end, or 30 s heard when the length is unknown.
fn autoplay_threshold_met(position: f64, duration: f64, heard_secs: f64) -> bool {
    if duration > 0.0 {
        position >= duration * 0.5 || duration - position <= AUTOPLAY_END_WINDOW_SECS
    } else {
        heard_secs >= AUTOPLAY_UNKNOWN_HEARD_SECS
    }
}

/// A deferred `track_radio` request from `play_with_radio`, flushed on sound, timeout, or skip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct DeferredRadio {
    pub(in crate::app) seed: String,
    pub(in crate::app) queue_generation: u64,
    pub(in crate::app) radio_generation: u64,
}

/// Where the playing track's audio comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum AudioSource {
    Streaming,
    CachedCopy,
    Download,
    YourFile,
}

/// What Stats for nerds shows about the playing track.
#[derive(Debug, Clone, Default)]
pub(in crate::app) struct PlayingDetails {
    pub codec: String,
    pub bitrate_kbps: f64,
    pub itag: u32,
    pub size: u64,
    pub premium: bool,
    pub loudness_db: Option<f32>,
    pub format: Option<crate::audio::PlayingFormat>,
    pub source: Option<AudioSource>,
    pub serving_client: Option<&'static str>,
}

/// A file is checked against its owners before the copy flags count.
fn classify_audio_source(
    file: Option<&Path>,
    from_copy: bool,
    from_memory_copy: bool,
    is_local: impl FnOnce(&Path) -> bool,
    is_download: impl FnOnce(&Path) -> bool,
    is_cache: impl FnOnce(&Path) -> bool,
) -> AudioSource {
    match file {
        Some(path) if is_local(path) => AudioSource::YourFile,
        Some(path) if is_download(path) => AudioSource::Download,
        Some(path) if is_cache(path) => AudioSource::CachedCopy,
        Some(_) => AudioSource::YourFile,
        None if from_copy || from_memory_copy => AudioSource::CachedCopy,
        None => AudioSource::Streaming,
    }
}

/// A mid-stream refresh's client wins over the first one, even when it is unknown.
fn resolve_serving_client(
    stream: &ResolvedStream,
    refreshed: Option<Option<&'static str>>,
) -> Option<&'static str> {
    match refreshed {
        Some(client) => client,
        None => stream.serving_client(),
    }
}

/// What keeps the 250 ms tick running.
#[derive(Default)]
struct TickBusy {
    casting: bool,
    cast_playing: bool,
    local_active: bool,
    filling: bool,
    mini_open: bool,
    playing_now: bool,
    settings_visible: bool,
}

/// While casting only the receiver's playing counts, not the local engine's.
fn tick_busy(state: TickBusy) -> bool {
    let playback_active = if state.casting {
        state.cast_playing
    } else {
        state.local_active
    };
    playback_active
        || state.filling
        || (state.mini_open && state.playing_now)
        || state.settings_visible
}

/// Non-essential network requests held back on non-gapless starts so audio wins the connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct DeferredStart {
    pub(in crate::app) generation: u64,
    pub(in crate::app) track_id: String,
    pub(in crate::app) radio: Option<DeferredRadio>,
    pub(in crate::app) cover: bool,
    pub(in crate::app) replays: bool,
    pub(in crate::app) motion: bool,
    pub(in crate::app) lyrics: bool,
    pub(in crate::app) sponsor: bool,
}

impl DeferredStart {
    pub(in crate::app) fn is_empty(&self) -> bool {
        self.radio.is_none()
            && !self.cover
            && !self.replays
            && !self.motion
            && !self.lyrics
            && !self.sponsor
    }

    /// Carries unfinished work across a same-track retry (e.g. `force_free` or reopen),
    /// and keeps the slot armed while a rating is owed.
    pub(in crate::app) fn carry_or_replace(
        previous: Option<Self>,
        mut incoming: Self,
        keep_for_rating: bool,
    ) -> Option<Self> {
        if let Some(prev) = previous
            && prev.track_id == incoming.track_id
        {
            incoming.radio = incoming.radio.or(prev.radio);
            incoming.cover |= prev.cover;
            incoming.replays |= prev.replays;
            incoming.motion |= prev.motion;
            incoming.lyrics |= prev.lyrics;
            incoming.sponsor |= prev.sponsor;
        }
        (!incoming.is_empty() || keep_for_rating).then_some(incoming)
    }
}

/// Stream URLs last about six hours; keeping them for three avoids repeat resolves.
pub(super) const PREFETCH_FRESH: Duration = Duration::from_secs(3 * 60 * 60);
const MAX_CONSECUTIVE_FAILURES: u32 = 3;
/// Opening a song again after its connection dropped, each try waiting
/// `REOPEN_AFTER` longer than the last.
const MAX_REOPENS: u32 = 3;
const REOPEN_AFTER: Duration = Duration::from_secs(5);
/// How long a song stopped offline waits for the network, so music never
/// starts hours later.
const CARRY_ON_WITHIN: Duration = Duration::from_secs(10 * 60);
/// Idle ticks before the tick stops, so a seek or pause the engine applies
/// a moment later still shows.
const IDLE_TICKS: u8 = 4;

impl App {
    pub(super) fn start_current(self: &Rc<Self>) {
        self.start_current_with_radio(None);
    }

    pub(in crate::app) fn start_current_with_radio(self: &Rc<Self>, radio: Option<DeferredRadio>) {
        let Some(track) = self.state.borrow().queue.current().cloned() else {
            self.stop();
            return;
        };
        let story = self.is_playing_story_soundtrack();
        let track = if story {
            track
        } else {
            self.with_picked_version(track)
        };
        self.forget_guess();
        self.cancel_prefetches(Some(&track.id));
        self.cancel_stale_ai_tag_lookups();
        self.cancel_stale_sponsorblock(true);
        let same_track = self.ui().global::<ApiGlobal>().get_playing_id() == track.id.as_str();
        let carrying_play = {
            let playback = &self.state.borrow().playback;
            playback.reopening(&track.id)
                || playback
                    .resume
                    .as_ref()
                    .is_some_and(|(id, _)| *id == track.id)
        };
        if !story {
            if same_track || carrying_play {
                self.pause_now_playing_scrobble();
            } else {
                self.cancel_now_playing_scrobble();
            }
        }
        // A different song starting never drops a previous song's pending radio if same queue.
        let previous_deferred = self.deferred_start.borrow_mut().take();
        if let Some(prev) = &previous_deferred
            && prev.track_id != track.id
            && let Some(old_radio) = prev.radio.clone()
        {
            self.fetch_deferred_radio(old_radio);
        }
        self.forget_carry_on();
        // Any start drops the hand-back; only this song's own start carries its play.
        let handed_back =
            (self.state.borrow_mut().playback.handed_back.take()).is_some_and(|id| id == track.id);
        if self.is_casting() {
            self.deferred_timer.stop();
            // A same-track retry's radio was kept above for the carry; Cast has none, so send it now.
            let kept = previous_deferred
                .filter(|prev| prev.track_id == track.id)
                .and_then(|prev| prev.radio);
            for radio in radio.into_iter().chain(kept) {
                self.fetch_deferred_radio(radio);
            }
            let old_gen = {
                let mut state = self.state.borrow_mut();
                state.resume_place();
                state.playback.generation
            };
            self.cast_start(track, self.resume_position(), true);
            if handed_back {
                self.carry_play(old_gen);
            }
            return;
        }
        let (generation, fades, carried_play) = {
            let mut state = self.state.borrow_mut();
            let fade_on_skip = state.settings.fade_on_skip;
            let playback = &mut state.playback;
            // Another song chosen as one plays, not a failure or retry moving on.
            let fades = fade_on_skip
                && playback.started
                && playback.failures == 0
                && (playback.playing.as_ref()).is_some_and(|(id, ..)| *id != track.id)
                && !self.player.is_paused();
            let old_gen = playback.generation;
            let recorded = playback.play_recorded == Some(old_gen);
            playback.generation += 1;
            let new_gen = playback.generation;
            playback.started = false;
            playback.duration = track.seconds();
            playback.requested_at = Some(Instant::now());
            playback.playing_item_id = 0;
            playback.playing_from_memory_copy = false;
            playback.version_tried = None;
            if playback.exhausted_autoplay_seed.as_deref() != Some(track.id.as_str()) {
                playback.exhausted_autoplay_seed = None;
            }
            // reuse the queued stream if skipping straight to it, unless retrying free
            if playback
                .queued
                .as_ref()
                .is_some_and(|(id, ..)| *id == track.id)
                && playback.force_free.as_ref() != Some(&track.id)
            {
                playback.unqueue();
            } else {
                playback.forget_queued();
            }
            // A reopened, restored, or Cast-returned song carries on without a second play.
            let mut carried_play = None;
            let reopening = playback.reopening(&track.id);
            if !reopening {
                playback.reopen = None;
            }
            if !story && (handed_back || (carrying_play && recorded)) {
                playback.play_recorded = Some(new_gen);
                carried_play = Some((old_gen, new_gen));
            }
            if !story {
                state.resume_place();
            }
            (new_gen, fades, carried_play)
        };
        if let Some((old_gen, new_gen)) = carried_play {
            self.carry_now_playing_generation(old_gen, new_gen);
        }
        // A whole download played again is kept; any other is cancelled now,
        // so a decoder blocked on it wakes.
        let held = self.held_stream(&track.id);
        let replay = held.is_some();
        let prefetched =
            held.or_else(|| self.state.borrow_mut().playback.take_prefetched(&track.id));
        if replay {
            self.player.halt();
        } else if fades && prefetched.is_some() {
            // Only with its stream at hand, as one still resolving would
            // leave the fade to silence.
            self.player.skip();
        } else {
            self.player.stop();
        }
        self.player.set_paused(false);
        if !self.player.is_paused() {
            self.player.prepare();
        }
        // Once the last sound is stopped or fading, so none is decoded again
        // at the new speed.
        self.apply_speed();

        let fast = prefetched.is_some()
            || track.is_local()
            || self.state.borrow().downloads.contains(&track.id)
            || self.has_own_flac(&track);
        let mut deferred = self.present_deferred(&track, self.resume_position());
        deferred.generation = generation;
        deferred.radio = radio;
        let keep_for_rating = self.state.borrow().owed_rating.is_some();
        let carried = DeferredStart::carry_or_replace(previous_deferred, deferred, keep_for_rating);
        *self.deferred_start.borrow_mut() = carried;
        if self.deferred_start.borrow().is_some() {
            let delay = if fast {
                DEFERRED_FALLBACK
            } else {
                INITIAL_DEFERRED_FALLBACK
            };
            self.arm_deferred_timer(generation, delay);
        } else {
            self.deferred_timer.stop();
        }

        let ui = self.ui();
        self.show_loading(true);
        ui.set_np_quality(SharedString::new());
        ui.set_np_premium(false);
        self.refresh_stats();

        let resolved_at = prefetched.as_ref().map_or_else(Instant::now, |(_, at)| *at);
        let prefetched = prefetched.map(|(stream, _)| stream);
        let resolve = self.resolve_future(&track, prefetched, false);
        let handle = self.spawn(resolve, move |app, result| {
            if app.state.borrow().playback.generation != generation {
                return;
            }
            let reopening = app.state.borrow().playback.reopening(&track.id);
            match result {
                Ok(stream) => {
                    app.load_stream(&track.id, stream, resolved_at, replay);
                    if !fast {
                        app.tighten_deferred_fallback(generation);
                    }
                }
                // Still offline.
                Err(e) if reopening => app.connection_lost(&e),
                Err(e) => app.resolve_refused(track, e),
            }
        });
        if let Some(old) = self.stream_resolve.replace(Some(handle)) {
            old.abort();
        }
    }

    /// Counts a start made since `old_gen` as the play already recorded then.
    pub(super) fn carry_play(&self, old_gen: u64) {
        let new_gen = {
            let playback = &mut self.state.borrow_mut().playback;
            if playback.generation == old_gen {
                return;
            }
            playback.play_recorded = Some(playback.generation);
            playback.generation
        };
        self.carry_now_playing_generation(old_gen, new_gen);
    }

    pub(super) fn arm_deferred_timer(self: &Rc<Self>, generation: u64, delay: Duration) {
        self.after(&self.deferred_timer, delay, move |app| {
            app.flush_deferred(Some(generation))
        });
    }

    /// Shortens the deferred fallback to 300 ms once a network-resolved stream begins loading.
    pub(super) fn tighten_deferred_fallback(self: &Rc<Self>, generation: u64) {
        let matches = self
            .deferred_start
            .borrow()
            .as_ref()
            .is_some_and(|d| d.generation == generation);
        if matches && !self.player.is_paused() {
            self.arm_deferred_timer(generation, DEFERRED_FALLBACK);
        }
    }

    /// Launches any deferred `track_radio` right away so skips never lose it.
    pub(in crate::app) fn flush_pending_radio(self: &Rc<Self>) {
        let radio = self
            .deferred_start
            .borrow_mut()
            .as_mut()
            .and_then(|d| d.radio.take());
        if let Some(radio) = radio {
            self.fetch_deferred_radio(radio);
        }
    }

    /// Cancels deferred tap-time UI fetches without dropping a pending radio.
    pub(in crate::app) fn clear_deferred(self: &Rc<Self>) {
        self.deferred_timer.stop();
        let Some(mut deferred) = self.deferred_start.borrow_mut().take() else {
            return;
        };
        if let Some(radio) = deferred.radio.take() {
            self.fetch_deferred_radio(radio);
        }
        self.clear_deferred_lyrics(&deferred);
    }

    fn clear_deferred_lyrics(&self, deferred: &DeferredStart) {
        if !deferred.lyrics {
            return;
        }
        let fetching = {
            let lyrics = &self.state.borrow().lyrics;
            lyrics.is_shown_for(&deferred.track_id) && lyrics.is_fetching(&deferred.track_id)
        };
        if !fetching {
            self.ui().set_lyrics_loading(false);
        }
    }

    /// Runs every deferred tap-time request once sound starts or the 300 ms fallback fires.
    pub(in crate::app) fn flush_deferred(self: &Rc<Self>, only_generation: Option<u64>) {
        let deferred = {
            let mut slot = self.deferred_start.borrow_mut();
            if let Some(expected) = only_generation
                && slot.as_ref().is_some_and(|d| d.generation != expected)
            {
                return;
            }
            slot.take()
        };
        self.deferred_timer.stop();
        let Some(mut deferred) = deferred else {
            return;
        };
        if let Some(radio) = deferred.radio.take() {
            self.fetch_deferred_radio(radio);
        }
        let still_current = self.state.borrow().playback.generation == deferred.generation
            && self
                .state
                .borrow()
                .queue
                .current()
                .is_some_and(|t| t.id == deferred.track_id);
        if !still_current {
            self.clear_deferred_lyrics(&deferred);
            // Ends the open tab's wait, or asks for the song now playing.
            self.load_related();
            return;
        }
        if deferred.cover {
            self.load_cover();
        }
        let load_rating = {
            let mut state = self.state.borrow_mut();
            state
                .owed_rating
                .take()
                .is_some_and(|owed| owed == state.rating_generation)
        };
        if load_rating {
            self.load_rating(deferred.track_id.clone());
        }
        // After the rating, so it can usually read its tab from that `/next`.
        self.load_related();
        if deferred.replays {
            self.load_replays();
        }
        if deferred.motion {
            self.refresh_motion();
        }
        if deferred.lyrics {
            self.load_lyrics();
        }
        if deferred.sponsor {
            self.load_sponsorblock();
        }
    }

    fn load_stream(
        self: &Rc<Self>,
        id: &str,
        mut stream: ResolvedStream,
        resolved_at: Instant,
        from_memory_copy: bool,
    ) {
        let start_at = self.resume_position();
        let cache_key = resolve::automix_key(id, &stream);
        let item_id = {
            let playback = &mut self.state.borrow_mut().playback;
            let item_id = playback.alloc_item_id();
            playback.playing_item_id = item_id;
            playback.playing_from_memory_copy = from_memory_copy;
            playback.prune_refreshed_clients();
            item_id
        };
        self.player.load_cached(
            self.stream_spec(id, &mut stream, start_at, item_id),
            cache_key,
        );
        // A load drops the engine's loop, so a reload of the same song sets it again.
        if self.looping() {
            let ui = self.ui();
            self.set_loop(ui.get_loop_start(), ui.get_loop_end());
        }
        self.show_stream(&stream);
        (self.state.borrow_mut().playback).set_playing(id.to_owned(), stream, resolved_at);
        self.refresh_stats();
    }

    /// The playing track's stream, decoded format, source and serving client, for Stats for nerds.
    pub(in crate::app) fn playing_details(&self) -> Option<PlayingDetails> {
        let state = self.state.borrow();
        let playback = &state.playback;
        let current_id = state.queue.current().map(|t| t.id.as_str())?;
        let (playing_id, stream, _) = playback.playing.as_ref()?;
        if playing_id != current_id {
            return None;
        }
        let item_id = playback.playing_item_id;
        let refreshed = (item_id != 0)
            .then(|| {
                (playback.refreshed_clients.lock())
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(&item_id)
                    .copied()
            })
            .flatten();
        let format = self.player.playing_format(item_id);
        let source = format.map(|fmt| {
            classify_audio_source(
                stream.file.as_deref(),
                fmt.from_copy,
                playback.playing_from_memory_copy,
                crate::local::owns,
                crate::downloads::owns,
                |p| AudioCache::default().owns(p),
            )
        });
        Some(PlayingDetails {
            codec: stream.codec.clone(),
            bitrate_kbps: stream.bitrate_kbps,
            itag: stream.itag,
            size: stream.size,
            premium: stream.premium,
            loudness_db: stream.levelled_loudness_db(),
            format,
            source,
            serving_client: resolve_serving_client(stream, refreshed),
        })
    }

    /// Opens the song again where it stopped, a few times, then stops on it
    /// for Play, or the network coming back, to carry on.
    fn connection_lost(self: &Rc<Self>, error: &str) {
        log::warn!("lost the connection: {error}");
        if self.story_soundtrack_track_failed() {
            return;
        }
        let position = self.player.position();
        let (id, sounded, tries, generation, may_carry_on) = {
            let mut state = self.state.borrow_mut();
            let Some(id) = state.queue.current().map(|t| t.id.clone()) else {
                return;
            };
            let playback = &mut state.playback;
            let sounded = playback.started;
            let tries = playback.reopen_try(&id, position);
            playback.started = false;
            (
                id,
                sounded,
                tries,
                playback.generation,
                playback.may_carry_on(),
            )
        };
        let paused = self.player.is_paused();
        if paused || tries > MAX_REOPENS {
            if tries > MAX_REOPENS {
                self.toast(tr!("Lost the connection. Press play to carry on."));
            }
            self.stop();
            // Gave up while playing, not the user's pause.
            if !paused && may_carry_on {
                self.carry_on_when_online();
            }
            return;
        }
        if tries == 1 {
            self.toast(tr!("Lost the connection; trying again"));
        }
        self.show_loading(true);
        let weak = Rc::downgrade(self);
        Timer::single_shot(REOPEN_AFTER * tries, move || {
            let Some(app) = weak.upgrade() else { return };
            // A late event may have sent it after the song played on.
            let due = {
                let playback = &app.state.borrow().playback;
                playback.generation == generation && !playback.started && playback.reopen.is_some()
            };
            if !due {
                return;
            }
            {
                // The download gave up ahead of the sound, which played on
                // through what was buffered, unless sought since.
                let resume = &mut app.state.borrow_mut().playback.resume;
                if sounded && *resume == Some((id.clone(), position)) {
                    *resume = Some((id, app.player.position()));
                }
            }
            if app.player.is_paused() {
                // Play then opens it.
                app.show_loading(false);
            } else {
                app.start_current();
            }
        });
    }

    /// Carries on the song just stopped offline once Windows says the
    /// internet is back, if left alone since.
    fn carry_on_when_online(self: &Rc<Self>) {
        let Some(online) = Online::watch() else {
            return;
        };
        let generation = self.state.borrow().playback.generation;
        // Wall-clock, as the PC may sleep through the wait.
        let armed = SystemTime::now();
        let wait = self.spawn(
            async move {
                tokio::time::timeout(CARRY_ON_WITHIN, online.back())
                    .await
                    .ok()
            },
            move |app, back| {
                let due = {
                    let state = app.state.borrow();
                    let playback = &state.playback;
                    back.is_some()
                        && armed.elapsed().is_ok_and(|e| e < CARRY_ON_WITHIN)
                        && playback.generation == generation
                        && (state.queue.current()).is_some_and(|t| playback.reopening(&t.id))
                };
                // Taken, as by a pause, after the wait ended.
                if !due || !app.stopped() || app.network_wait.take().is_none() {
                    return;
                }
                app.state.borrow_mut().playback.carry_on();
                app.toast(tr!("Back online; carrying on"));
                app.start_current();
            },
        );
        self.network_wait.set(Some(wait));
    }

    /// Leaves a song stopped offline to Play.
    pub(in crate::app) fn forget_carry_on(&self) {
        if let Some(wait) = self.network_wait.take() {
            wait.abort();
        }
    }

    fn playback_failed(self: &Rc<Self>, title: &str, error: &str) {
        log::warn!("playback failed: {error}");
        // A kept copy that will not play gets one retry from the network, and
        // a Premium stream one on the free stream.
        let retry = {
            let mut state = self.state.borrow_mut();
            let State {
                queue, playback, ..
            } = &mut *state;
            let id = queue.current().map(|t| t.id.clone());
            // One that would not play is never played again from memory. The
            // playing stream may be the last song's, should this one not have resolved.
            let kept = playback.playing.take().is_some_and(|(playing, stream, _)| {
                if id.as_ref() != Some(&playing) {
                    return false;
                }
                // The user's own file steps aside, leaving any copy kept to play.
                if (stream.file.as_deref()).is_some_and(|f| self.own_flac_failed(&playing, f)) {
                    return true;
                }
                // Played from memory or kept as it streamed, the copy is refused.
                let cache = AudioCache::default();
                cache.failed_to_play(&playing);
                stream.file.is_some_and(|f| cache.owns(&f))
            });
            // A retry that fails before it sounds still carries the play.
            let old_gen = playback.generation;
            let recorded = playback.play_recorded == Some(old_gen);
            match id {
                Some(id)
                    if kept
                        || playback.current_premium
                            && playback.force_free.as_ref() != Some(&id) =>
                {
                    if !kept {
                        playback.current_premium = false;
                        playback.force_free = Some(id.clone());
                        playback.prefetched.clear();
                    }
                    // carry on from where playback reached unless it was right at the end
                    let position = self.player.position();
                    let carry_on = playback.started
                        && (playback.duration <= 0.0 || position < playback.duration - 1.0);
                    if carry_on {
                        playback.resume = Some((id.clone(), position));
                    }
                    Some((id, carry_on || recorded, kept, old_gen))
                }
                _ => None,
            }
        };
        if let Some((id, carry_play, kept, old_gen)) = retry {
            if kept {
                log::warn!("{id}: its file failed to play ({error}); streaming it instead");
            } else {
                self.premium.suspect_player();
                premium::diag(format!(
                    "{id}: Premium stream failed to play ({error}); retrying the free stream"
                ));
            }
            self.start_current();
            if carry_play {
                self.carry_play(old_gen);
            }
            return;
        }
        if self.story_soundtrack_track_failed() {
            return;
        }
        let failures = {
            let mut state = self.state.borrow_mut();
            state.playback.failures += 1;
            state.playback.failures
        };
        // Offline, a failed song gives way quietly to the next one this PC holds.
        if failures < MAX_CONSECUTIVE_FAILURES
            && crate::platform::network::offline()
            && !self.is_casting()
        {
            let Some(at) = self.next_offline() else {
                self.stop();
                self.clear_song_sleep();
                return self.toast(tr!(
                    "You're offline, and nothing else in the queue is downloaded."
                ));
            };
            // Not `chosen`, which would reset `failures`.
            self.flush_pending_radio();
            self.state.borrow_mut().queue.jump(at);
            return self.start_current();
        }
        self.toast(tr!(
            "Couldn't play \u{201c}{}\u{201d}: {}",
            title,
            toast_reason(error)
        ));
        let has_next = self.state.borrow().queue.peek_next().is_some();
        if failures < MAX_CONSECUTIVE_FAILURES && has_next {
            self.next_after_failure();
        } else {
            // Stopped like any other end, so the device does not run on.
            self.stop();
            if !has_next {
                self.clear_song_sleep();
            }
        }
    }

    /// The next queued song this PC holds, looking once more after queueing
    /// the downloads should none be.
    fn next_offline(self: &Rc<Self>) -> Option<usize> {
        let find = || {
            let state = self.state.borrow();
            let cache = AudioCache::default();
            let kept = |t: &Track| self.plays_offline(t, &cache);
            // Its picked version, or the original should only that be kept.
            let held = |t: &Track| kept(t) || state.versions.version(&t.id).is_some_and(kept);
            state.queue.next_matching(held)
        };
        find().or_else(|| {
            self.queue_downloads_offline();
            find()
        })
    }

    pub(super) fn on_player_event(self: &Rc<Self>, kind: &str, message: &str) {
        // A late event from the local engine must not move a queue the receiver is playing.
        let local_only = matches!(kind, "started" | "advanced" | "ended" | "dropped" | "error");
        if local_only && self.is_casting() {
            return;
        }
        match kind {
            "started" => {
                // One paused while loading starts with its bar to fill.
                self.wake_tick();
                let (waited, premium_stream, recorded) = {
                    let mut state = self.state.borrow_mut();
                    let playback = &mut state.playback;
                    playback.started = true;
                    // Not `failures`: a song that sounds and then fails, as every one
                    // does once googlevideo cuts all clients off, counts towards
                    // the run that stops. Played through, chosen (`skip`, `previous`,
                    // a queue row) or replayed resets it.
                    playback.reopen = None;
                    playback.resume = None;
                    let waited = playback.requested_at.take().map(|t| t.elapsed());
                    let recorded = playback.play_recorded.take() == Some(playback.generation);
                    (waited, playback.current_premium, recorded)
                };
                let story = self.is_playing_story_soundtrack();
                if !story {
                    if !recorded {
                        self.record_play();
                    } else if !self.player.is_paused() {
                        self.scrobble_paused(false);
                    }
                }
                if let Some(waited) = waited {
                    let line = format!(
                        "first sound after {} ms ({}, {})",
                        waited.as_millis(),
                        if premium_stream { "Premium" } else { "free" },
                        self.ui().get_np_quality()
                    );
                    if premium_stream || premium_dry_run() {
                        premium::diag(&line);
                    } else {
                        log::info!("{line}");
                    }
                }
                self.show_loading(false);
                self.sync_eq();
                self.refresh_stats();
                self.flush_deferred(None);
                // Restored paused songs or early deferred flushes still need motion and replays.
                if !self.player.is_paused() {
                    self.ensure_media_controls();
                    if !story {
                        if !self.motion_busy() {
                            self.refresh_motion();
                        }
                        self.load_replays();
                    }
                }
                self.report_playback();
                if story {
                    self.sync_story_soundtrack_ui();
                } else {
                    self.maybe_schedule_automix_save();
                    if !self.player.is_paused() {
                        self.check_sponsorblock(self.position());
                    }
                    self.schedule_prefetch_next();
                }
            }
            "advanced" => self.advance_gapless(),
            "next-dropped" => self.state.borrow_mut().playback.unqueue(),
            "loop-dropped" => self.set_loop(-1.0, -1.0),
            // A stream that dropped is kept, so its track rides out the
            // drop as it plays rather than failing to resolve offline.
            "next-failed" if message != "dropped" => {
                let playback = &mut self.state.borrow_mut().playback;
                playback.queued_failed = true;
                // A kept copy that would not open is refused before it is
                // current, and the user's own file steps aside.
                if let Some((id, stream, _)) = &playback.queued
                    && let Some(file) = &stream.file
                {
                    let own = self.own_flac_failed(id, file);
                    let cache = AudioCache::default();
                    if !own && cache.owns(file) {
                        cache.failed_to_play(id);
                    }
                }
            }
            "ended" => {
                self.state.borrow_mut().playback.failures = 0;
                self.mark_ended();
                if self.sleep_at_end() {
                    self.refresh_stats();
                } else {
                    self.next(false);
                }
            }
            "dropped" => self.connection_lost(message),
            // The player paused itself; the rest follows as for the user's pause.
            "unplugged" if !self.is_casting() => {
                self.set_paused(true);
                self.toast(tr!("Paused, as the device playing was unplugged"));
            }
            "no-device" => {
                self.refresh_stats();
                self.toast(tr!("No audio output device"));
            }
            "output" => {
                *self.playing_on.borrow_mut() = Some(message.to_owned());
                // Windows' default as opened, newer than the last listing.
                if self.state.borrow().settings.output_device.is_none() {
                    *self.default_output.borrow_mut() = Some(message.to_owned());
                }
                self.output_changed();
            }
            "error" => {
                let title = self
                    .state
                    .borrow()
                    .queue
                    .current()
                    .map(|t| t.title.clone())
                    .unwrap_or_default();
                self.playback_failed(&title, message);
            }
            "check-lyrics-pass" => self.check_lyrics_pass(),
            "check-lossless-pass" => self.check_lossless_pass(),
            _ => {}
        }
    }

    /// Schedules the next track's prefetch after the settle delay.
    pub(super) fn prefetch_next(self: &Rc<Self>) {
        self.schedule_prefetch_next();
    }

    /// Cancels the pending prefetch timer and aborts every in-flight prefetch except `keep`.
    pub(in crate::app) fn cancel_prefetches(&self, keep: Option<&str>) {
        self.prefetch_timer.stop();
        *self.prefetch_pending.borrow_mut() = None;
        self.abort_stale_prefetches(&[keep], None);
        self.cancel_song_version_lookups(keep);
        let playback = &mut self.state.borrow_mut().playback;
        if playback.version_tried.as_deref() != keep {
            playback.version_tried = None;
        }
    }

    fn abort_stale_prefetches(&self, keep: &[Option<&str>], keep_swap: Option<(&str, &str)>) {
        let mut handles = self.prefetch_handles.borrow_mut();
        let mut aborted = Vec::new();
        handles.retain(|key, handle| {
            let (swap_video, song_id) = parse_prefetch_key(key);
            let retain = match swap_video {
                Some(video_id) => keep_swap == Some((video_id, song_id)),
                None => keep.contains(&Some(song_id)),
            };
            if !retain {
                handle.abort();
                aborted.push(song_id.to_owned());
            }
            retain
        });
        drop(handles);
        if !aborted.is_empty() {
            let prefetching = &mut self.state.borrow_mut().playback.prefetching;
            for id in aborted {
                prefetching.remove(&id);
            }
        }
    }

    /// Arms a 4 s settle delay (or 0 s near track end) before prefetching the next track.
    pub(super) fn schedule_prefetch_next(self: &Rc<Self>) {
        // A skip that stopped for a radio on its way carries on into it immediately.
        let (skipped, started, generation, duration, story, end_of_song) = {
            let state = &mut *self.state.borrow_mut();
            let due = state.playback.skip_due();
            let blocked = &state.settings.blocked_artists;
            let skipped = (state.queue.current().filter(|_| due)).map(|t| {
                let uid = state
                    .queue
                    .current_uid()
                    .filter(|_| blocked.has(t) || state.settings.blocked_songs.has(t));
                (t.id.clone(), uid)
            });
            if state.queue.peek_next().is_some() {
                state.playback.exhausted_autoplay_seed = None;
            }
            (
                skipped,
                state.playback.started,
                state.playback.generation,
                state.playback.duration,
                state.is_playing_story_soundtrack(),
                state.sleep == Some(sleep::Sleep::EndOfSong),
            )
        };
        if let Some((id, blocked_uid)) = skipped {
            self.skip_past(&id);
            // A blocked artist's entry goes, as when skipped at once.
            let row = blocked_uid.and_then(|uid| self.state.borrow().queue.find_uid(uid));
            self.queue_remove(row.into_iter().collect());
            return;
        }
        if story || end_of_song {
            self.prefetch_timer.stop();
            *self.prefetch_pending.borrow_mut() = None;
            let current_id = self.state.borrow().queue.current().map(|t| t.id.clone());
            self.abort_stale_prefetches(&[current_id.as_deref()], None);
            self.cancel_song_version_lookups(None);
            self.prefetch_sung();
            return;
        }
        if self.is_casting() {
            self.prefetch_timer.stop();
            *self.prefetch_pending.borrow_mut() = None;
            self.smart_top_up();
            self.cast_sync();
            return;
        }
        // Let the current song have the network until it sounds.
        if !started {
            self.prefetch_timer.stop();
            *self.prefetch_pending.borrow_mut() = None;
            let current_id = self.state.borrow().queue.current().map(|t| t.id.clone());
            self.abort_stale_prefetches(&[current_id.as_deref()], None);
            self.cancel_song_version_lookups(None);
            self.prefetch_sung();
            return;
        }
        // Smart Shuffle places its recommendations first, as the next track may be one of them.
        self.smart_top_up();
        let (current_id, next_id, known_song_id) = {
            let state = self.state.borrow();
            let next_id = state.queue.peek_next().map(|t| t.id.clone());
            let known_song = next_id
                .as_deref()
                .and_then(|id| state.song_versions.peek(id).flatten().map(|s| s.id.clone()));
            (
                state.queue.current().map(|t| t.id.clone()),
                next_id,
                known_song,
            )
        };
        let keep_swap = match (next_id.as_deref(), known_song_id.as_deref()) {
            (Some(video), Some(song))
                if !self.skips_prefetch() && current_id.as_deref() != Some(video) =>
            {
                Some((video, song))
            }
            _ => None,
        };
        self.abort_stale_prefetches(&[current_id.as_deref(), next_id.as_deref()], keep_swap);
        let keep_lookup = (!self.skips_prefetch()
            || self.state.borrow().playback.version_tried.as_deref() == next_id.as_deref())
        .then_some(next_id.as_deref())
        .flatten();
        self.cancel_song_version_lookups(keep_lookup);
        if next_id.is_none() {
            self.prefetch_timer.stop();
            *self.prefetch_pending.borrow_mut() = None;
            self.prefetch_sung();
            return;
        }
        // Defer while paused; unpausing re-arms the settle timer.
        if self.player.is_paused() {
            self.prefetch_timer.stop();
            *self.prefetch_pending.borrow_mut() = next_id;
            self.prefetch_sung();
            return;
        }
        let delay = prefetch_delay(self.player.position(), duration);
        if delay.is_zero() {
            self.prefetch_timer.stop();
            *self.prefetch_pending.borrow_mut() = None;
            self.run_prefetch_next();
            return;
        }
        // Keep the running 4 s settle timer intact when the upcoming track ID did not change.
        if self.prefetch_timer.running() && *self.prefetch_pending.borrow() == next_id {
            self.prefetch_sung();
            return;
        }
        *self.prefetch_pending.borrow_mut() = next_id;
        self.after(&self.prefetch_timer, delay, move |app| {
            *app.prefetch_pending.borrow_mut() = None;
            let ready = {
                let state = app.state.borrow();
                state.playback.generation == generation
                    && state.playback.started
                    && !state.is_playing_story_soundtrack()
                    && state.sleep != Some(sleep::Sleep::EndOfSong)
            };
            if !ready || app.player.is_paused() {
                return;
            }
            app.run_prefetch_next();
        });
        self.prefetch_sung();
    }

    /// Runs once the settle timer fires: swaps picked/video versions first, then prefetches.
    fn run_prefetch_next(self: &Rc<Self>) {
        let (ready, peeked, current_id) = {
            let state = self.state.borrow();
            let ready = state.playback.started
                && !state.is_playing_story_soundtrack()
                && state.sleep != Some(sleep::Sleep::EndOfSong);
            (
                ready,
                state.queue.peek_next().cloned(),
                state.queue.current().map(|t| t.id.clone()),
            )
        };
        if !ready {
            return;
        }
        let Some(peeked) = peeked else {
            self.prefetch_sung();
            return;
        };
        // Never swap the song currently playing (as on repeat-one).
        let next = if current_id.as_deref() == Some(peeked.id.as_str()) {
            peeked
        } else {
            self.with_picked_version(peeked)
        };
        if next.video && current_id.as_deref() != Some(next.id.as_str()) {
            let eligible = self.may_swap(&next);
            let cached = if eligible {
                let mut state = self.state.borrow_mut();
                let entry = state.song_versions.get(&next.id).map(|o| o.cloned());
                entry.map(|song| song.filter(|s| !state.leaves_out(s)))
            } else {
                None
            };
            if eligible {
                match cached {
                    // Unknown video: wait for the song-version lookup before prefetching the video.
                    None if !self.skips_prefetch() => {
                        self.swap_in_song_version(&next);
                        return;
                    }
                    // Known song version: swap or resolve the song in the video's place.
                    Some(Some(song)) => {
                        let song_ready =
                            self.has_own_flac(&song) || self.held_stream(&song.id).is_some() || {
                                let state = self.state.borrow();
                                state.downloads.contains(&song.id)
                                    || state.playback.has_prefetched(&song.id)
                            };
                        if !self.skips_prefetch() || song_ready {
                            self.swap_in_song_version(&next);
                            return;
                        }
                    }
                    _ => {}
                }
            }
        }
        self.prefetch_resolved_next();
    }

    /// Prefetches artwork, lyrics, SponsorBlock, sung spans, and stream for the confirmed next track.
    pub(super) fn prefetch_resolved_next(self: &Rc<Self>) {
        let (ready, next) = {
            let state = self.state.borrow();
            let ready = state.playback.started
                && !state.is_playing_story_soundtrack()
                && state.sleep != Some(sleep::Sleep::EndOfSong);
            (ready, state.queue.peek_next().cloned())
        };
        if !ready {
            return;
        }
        let Some(next) = next else {
            self.prefetch_sung();
            return;
        };
        let skips = self.skips_prefetch();
        if !skips {
            // Never the song playing, as on repeat-one, which only its own start judges;
            // nothing is fetched for one taken out.
            let playing = self
                .state
                .borrow()
                .queue
                .current()
                .is_some_and(|t| t.id == next.id);
            if !playing && self.check_ai_label(&next, false) {
                return;
            }
            // At the sizes `present` shows the moment the track starts; the
            // queue panel loads its own while open.
            let art = next.thumb.clone();
            if self.ui().get_full_player()
                && !self.art_hidden.get()
                && let Some(url) = art.as_deref()
            {
                images::prefetch(&self.rt, url, images::COVER);
            }
            self.load_image(art, images::PLAYER, |_, _| {});
            self.prefetch_lyrics();
            self.prefetch_sponsorblock(next.clone());
        }
        // Disk/download/panel sung spans still apply even when background network is barred.
        self.prefetch_sung();
        if skips {
            return;
        }
        let should_resolve = {
            let state = self.state.borrow();
            !state.queue.current().is_some_and(|t| t.id == next.id)
                && !state.playback.has_prefetched(&next.id)
                && !state.playback.prefetching.contains(&next.id)
                && !self.has_own_flac(&next)
                && !state.downloads.contains(&next.id)
                && !next.is_local()
        };
        if should_resolve {
            self.resolve_ahead(&next);
        }
    }

    /// Resolves `track`'s stream and warms its first bytes ahead of gapless hand-off.
    fn resolve_ahead(self: &Rc<Self>, track: &Track) {
        let id = track.id.clone();
        (self.state.borrow_mut().playback.prefetching).insert(id.clone());
        let resolve = self.resolve_future(track, None, false);
        let task_id = Rc::new(Cell::new(None));
        let my_id = Rc::clone(&task_id);
        let key = id.clone();
        let handle = self.spawn(resolve, move |app, result| {
            let active =
                take_matching_handle(&mut app.prefetch_handles.borrow_mut(), &id, my_id.get());
            if !active {
                return;
            }
            let mut state = app.state.borrow_mut();
            state.playback.prefetching.remove(&id);
            match result {
                Ok(stream) => {
                    app.warm_stream(&stream);
                    state.playback.store_prefetched(id, stream, None);
                }
                Err(e) => log::debug!("prefetch failed: {e}"),
            }
        });
        task_id.set(Some(handle.id()));
        if let Some(old) = self.prefetch_handles.borrow_mut().insert(key, handle) {
            old.abort();
        }
    }

    /// Fetches a prefetched stream's first bytes on Tokio's blocking pool,
    /// as the download's blocking client must never run on its workers.
    pub(super) fn warm_stream(&self, stream: &ResolvedStream) {
        if !stream.needs_head() || self.skips_prefetch() {
            return;
        }
        let stream = stream.clone();
        self.rt
            .spawn_blocking(move || crate::streams::warm(&stream));
    }

    /// Starts autoplay radio from `on_tick` once the last track passes halfway or nears its end.
    fn maybe_extend_autoplay(self: &Rc<Self>, position: f64, duration: f64) {
        // Held back while Undo could still put the queue back, unless the song's nearly done.
        if self.is_paused()
            || self.is_playing_story_soundtrack()
            || (duration - position > AUTOPLAY_HELD_UNTIL && self.queue_edit_held())
        {
            return;
        }
        let due = {
            let mut state = self.state.borrow_mut();
            let State {
                settings,
                queue,
                playback,
                sleep,
                ..
            } = &mut *state;
            // Windows is asked about the network last, as this runs every tick.
            let eligible = playback.started
                && *sleep != Some(sleep::Sleep::EndOfSong)
                && settings.autoplay
                && queue.repeat == Repeat::Off
                && queue.peek_next().is_none()
                && !playback.extending
                && playback.autoplay_tried_gen != Some(playback.generation)
                && autoplay_threshold_met(
                    position,
                    duration,
                    playback.listening.heard().as_secs_f64(),
                )
                && queue.current().is_some_and(|t| {
                    (t.seeds_radio()
                        && playback.exhausted_autoplay_seed.as_deref() != Some(t.id.as_str()))
                        || crate::platform::network::offline()
                });
            if eligible {
                playback.autoplay_tried_gen = Some(playback.generation);
            }
            eligible
        };
        if due {
            self.extend_with_radio_if_ending();
        }
    }

    /// Queues a radio at the end of the queue so playback carries on.
    pub(super) fn extend_with_radio_if_ending(self: &Rc<Self>) {
        if self.is_playing_story_soundtrack() {
            return;
        }
        // Never from a song skipped past, whose radio failed to land.
        if self.state.borrow_mut().playback.skip_due() {
            return;
        }
        let offline = crate::platform::network::offline();
        let (seed, queue_generation, radio_generation) = {
            let state = self.state.borrow();
            if state.sleep == Some(sleep::Sleep::EndOfSong)
                || !state.settings.autoplay
                || state.queue.repeat != Repeat::Off
                || state.queue.peek_next().is_some()
                || state.playback.extending
            {
                return;
            }
            if offline {
                drop(state);
                self.queue_downloads_offline();
                return;
            }
            // A local file, upload or episode has no radio to carry on with.
            let Some(current) = state.queue.current().filter(|t| {
                t.seeds_radio()
                    && state.playback.exhausted_autoplay_seed.as_deref() != Some(t.id.as_str())
            }) else {
                return;
            };
            (
                current.id.clone(),
                state.queue_generation,
                state.playback.radio_generation,
            )
        };
        {
            let mut state = self.state.borrow_mut();
            state.playback.extending = true;
            state.playback.autoplayed = Some((seed.clone(), None));
        }
        let api = self.api.clone();
        let asked = seed.clone();
        self.spawn(
            async move { api.track_radio(&asked).await },
            move |app, result| {
                // Dropped, as from a song blocked, and `extending` cleared then.
                if app.state.borrow().playback.radio_generation != radio_generation {
                    return;
                }
                app.state.borrow_mut().playback.extending = false;
                // Another queue the radio is not for, or Replay's soundtrack holding
                // this one; should it end, `next` asks again.
                let replaced = app.state.borrow().queue_generation != queue_generation
                    || app.is_playing_story_soundtrack();
                match result {
                    Ok(_) if replaced => {}
                    Ok(tracks) => {
                        let first = app.state.borrow().queue.uid_mark();
                        app.append_unique(tracks);
                        let mut state = app.state.borrow_mut();
                        let end = state.queue.uid_mark();
                        if end == first {
                            state.playback.exhausted_autoplay_seed = Some(seed.clone());
                        }
                        // Should it still be this song's radio.
                        if let Some((song, entries)) = &mut state.playback.autoplayed
                            && *song == seed
                        {
                            *entries = Some(first..end);
                        }
                    }
                    Err(e) => {
                        log::warn!("autoplay radio failed: {e}");
                        if !replaced {
                            app.queue_downloads_offline();
                        }
                    }
                }
                // A skip that waited on it and was not taken would fire later.
                app.state.borrow_mut().playback.skip_waits = None;
            },
        );
    }

    /// Offline, autoplay plays on through the downloads not yet queued,
    /// shuffled, in place of a radio that couldn't load.
    pub(super) fn queue_downloads_offline(self: &Rc<Self>) {
        let tracks = {
            let mut state = self.state.borrow_mut();
            if !state.settings.autoplay || !crate::platform::network::offline() {
                return;
            }
            let queued: HashSet<&str> = state.queue.items().map(|t| t.id.as_str()).collect();
            let mut tracks: Vec<Track> = state
                .downloads
                .iter()
                .filter(|t| !queued.contains(t.id.as_str()))
                .cloned()
                .collect();
            state.filter_queue_tracks(&mut tracks, None);
            state.queue.shuffle(&mut tracks);
            tracks
        };
        self.append_filtered(tracks);
    }

    /// Drops the radio on its way to carry the queue on, so the queue's end
    /// may ask for one again.
    pub(super) fn cancel_extending(&self) {
        if let Some(deferred) = self.deferred_start.borrow_mut().as_mut() {
            deferred.radio = None;
        }
        let playback = &mut self.state.borrow_mut().playback;
        playback.radio_generation += 1;
        playback.extending = false;
    }

    /// Drops the radio autoplay queued, or is fetching, from a song disliked
    /// or blocked, with Smart Shuffle's picks put in since.
    pub(super) fn drop_autoplay_radio(self: &Rc<Self>, id: &str) {
        let radio = {
            let mut state = self.state.borrow_mut();
            let Some((_, entries)) = (state.playback.autoplayed).take_if(|(seed, _)| seed == id)
            else {
                return;
            };
            entries.map(|entries| state.queue.added(&entries))
        };
        match radio {
            Some(rows) => self.queue_remove(rows),
            // Still on its way, it would join behind the song skipped to.
            None => self.cancel_extending(),
        }
    }

    /// Cheap `Cell`-only visibility check for hot tick paths (no Win32 `IsIconic` syscall).
    pub(super) fn ui_visible(&self) -> bool {
        !self.art_hidden.get() && !self.hidden_paused.get()
    }

    fn desired_tick_interval(&self) -> Duration {
        if !self.ui_visible() && self.mini.borrow().is_none() {
            super::TICK_HIDDEN
        } else {
            super::TICK
        }
    }

    /// Adjusts `self.tick` between 250 ms (visible or mini player open) and 1000 ms (hidden).
    pub(in crate::app) fn sync_tick_interval(&self) {
        if !self.tick.running() {
            return;
        }
        let want = self.desired_tick_interval();
        if self.tick.interval() != want {
            self.tick.set_interval(want);
        }
    }

    /// Syncs playback UI properties that `on_tick` skips while the main window is hidden.
    pub(in crate::app) fn sync_visible_playback(self: &Rc<Self>) {
        let ui = self.ui();
        if !ui.get_has_track() {
            return;
        }
        let (started, duration) = {
            let playback = &self.state.borrow().playback;
            (playback.started, playback.duration)
        };
        let casting = self.is_casting();
        if casting {
            if self.is_casting_playing() {
                let position = cast::clamped_position(self.cast_position(), duration);
                ui.set_np_position(position as f32);
                self.show_lyric_line(position);
                self.update_active_chapter(position);
            }
        } else if started {
            let position = self.player.position();
            ui.set_np_position(position as f32);
            self.show_lyric_line(position);
            self.update_active_chapter(position);
            let buffered = self.player.buffered();
            self.np_buffered.set(buffered);
            ui.set_np_buffered(buffered);
            ui.set_np_loading(self.np_loading.get());
        }
    }

    /// Every write goes through here, as the tick pushes only flips of `np_loading`.
    pub(super) fn show_loading(&self, loading: bool) {
        self.np_loading.set(loading);
        self.ui().set_np_loading(loading);
        self.sync_mini_loading(loading);
    }

    pub(super) fn on_tick(self: &Rc<Self>) {
        self.close_cast_if_cloaked();
        let ui = self.ui();
        let settings_open = ui.get_settings_open();
        if self.settings_was_open.replace(settings_open) && !settings_open {
            self.on_settings_closed();
        }
        let ui_visible = self.ui_visible();
        let status = self.premium.status();
        if self.premium_shown.replace(status) != status {
            if status == PREMIUM_YES {
                crate::streams::evict_po_tokens();
            }
            ui.set_premium_status(
                match status {
                    PREMIUM_YES => tr!("Active: playing 256 kbps Premium streams."),
                    PREMIUM_NO => tr!("This account has no Premium; playing standard streams."),
                    _ => tr!("When signed in with YouTube Premium, plays 256 kbps Opus."),
                }
                .into(),
            );
            // Remembered across restarts either way, so neither answer is
            // asked for again on the first songs.
            let (known, none) = (status == PREMIUM_YES, status == PREMIUM_NO);
            let saved = {
                let settings = &self.state.borrow().settings;
                (settings.premium_account, settings.no_premium)
            };
            if (known || none) && saved != (known, none) {
                self.update_settings(|s| {
                    s.premium_account = known;
                    s.no_premium = none;
                });
            }
        }
        let (started, duration) = {
            let playback = &self.state.borrow().playback;
            (playback.started, playback.duration)
        };
        let casting = self.is_casting();
        let mut filling = false;
        let mut tick_position = None;
        if casting {
            if ui.get_has_track() && self.is_casting_playing() {
                let position = cast::clamped_position(self.cast_position(), duration);
                tick_position = Some(position);
                if ui_visible {
                    ui.set_np_position(position as f32);
                    self.show_lyric_line(position);
                    self.update_active_chapter(position);
                }
                self.listened(position);
                self.maybe_extend_autoplay(position, duration);
            }
        } else if ui.get_has_track() && started {
            let position = self.player.position();
            tick_position = Some(position);
            if ui_visible {
                ui.set_np_position(position as f32);
                self.show_lyric_line(position);
                self.update_active_chapter(position);
            }
            let story = self.is_playing_story_soundtrack();
            if !story {
                self.listened(position);
                if !self.player.is_paused() {
                    self.check_sponsorblock(position);
                }
            }
            let buffered = self.player.buffered();
            // Only while it moves, as a long stream's or a stalled one's never fills.
            let prev_buffered = self.np_buffered.replace(buffered);
            filling = buffered < 1.0 && buffered != prev_buffered;
            if ui_visible && buffered != prev_buffered {
                ui.set_np_buffered(buffered);
            }
            let stalled = self.player.is_buffering() && !self.player.is_paused();
            let loading = stalled && filling;
            if self.np_loading.replace(loading) != loading {
                if ui_visible {
                    ui.set_np_loading(loading);
                }
                self.sync_mini_loading(loading);
            }
            // Only when a stall may have started or ended, as the full check asks Windows.
            if stalled == self.eq_timer.running() {
                self.sync_eq();
            }
            // Once a stall ends, so it costs one resend rather than one a tick.
            if !stalled && !self.player.is_paused() {
                self.resync_reported(position);
            }
            if !story {
                self.update_gapless(position);
                self.maybe_extend_autoplay(position, duration);
            }
        }
        self.maybe_schedule_automix_save();
        if let Some(position) = tick_position {
            self.sync_mini_progress(position, duration);
        }
        let local_active = !casting && started && !self.player.is_paused();
        let busy = tick_busy(TickBusy {
            casting,
            cast_playing: casting && self.is_casting_playing(),
            local_active,
            filling,
            mini_open: self.mini.borrow().is_some(),
            playing_now: self.is_playing_now(),
            settings_visible: ui_visible && settings_open,
        });
        let idle = if busy { 0 } else { self.tick_idle.get() + 1 };
        self.tick_idle.set(idle);
        if idle >= IDLE_TICKS {
            self.tick.stop();
        } else {
            self.sync_tick_interval();
        }
    }

    /// Starts the tick again for something that needs it; idle, it stops.
    /// The first runs at once, so Play moves the bar and the words without
    /// waiting out a whole tick.
    pub(in crate::app) fn wake_tick(self: &Rc<Self>) {
        self.tick_idle.set(0);
        let interval = self.desired_tick_interval();
        if !self.tick.running() {
            if self.tick.interval().is_zero() {
                let weak = Rc::downgrade(self);
                self.tick.start(TimerMode::Repeated, interval, move || {
                    if let Some(app) = weak.upgrade() {
                        app.on_tick();
                    }
                });
            } else {
                if self.tick.interval() != interval {
                    self.tick.set_interval(interval);
                }
                self.tick.restart();
            }
            let weak = Rc::downgrade(self);
            Timer::single_shot(Duration::ZERO, move || {
                if let Some(app) = weak.upgrade() {
                    app.on_tick();
                }
            });
        } else if self.tick.interval() != interval {
            self.tick.set_interval(interval);
        }
    }
}

/// The toast's words for a failure: googlevideo refusing every URL it was
/// asked for reads better than the decoder's wrapping of the 403.
fn toast_reason(error: &str) -> &str {
    if error.contains("403 Forbidden") {
        tr!("YouTube refused the stream")
    } else {
        error
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty(generation: u64, track_id: &str) -> DeferredStart {
        DeferredStart {
            generation,
            track_id: track_id.into(),
            radio: None,
            cover: false,
            replays: false,
            motion: false,
            lyrics: false,
            sponsor: false,
        }
    }

    #[test]
    fn deferred_start_carries_across_same_track_retry_and_replaces_on_new_track() {
        let radio = DeferredRadio {
            seed: "song-a".into(),
            queue_generation: 3,
            radio_generation: 7,
        };
        let initial = DeferredStart {
            radio: Some(radio.clone()),
            replays: true,
            motion: true,
            lyrics: true,
            sponsor: true,
            ..empty(1, "song-a")
        };
        // free-path retry on the same song carries deferred radio and unfinished flags
        let retry = DeferredStart {
            cover: true,
            ..empty(2, "song-a")
        };
        let carried = DeferredStart::carry_or_replace(Some(initial), retry, false).unwrap();
        assert_eq!(carried.generation, 2);
        assert_eq!(carried.radio, Some(radio));
        assert!(carried.cover && carried.replays && carried.motion);
        assert!(carried.lyrics && carried.sponsor);

        // switching to a different track drops the previous track's flags
        let next = DeferredStart {
            lyrics: true,
            ..empty(3, "song-b")
        };
        let replaced = DeferredStart::carry_or_replace(Some(carried), next, false).unwrap();
        assert_eq!(replaced.track_id, "song-b");
        assert_eq!(replaced.radio, None);
        assert!(replaced.lyrics && !replaced.motion);

        // an empty entry collapses to None when no rating is owed
        assert_eq!(
            DeferredStart::carry_or_replace(None, empty(4, "song-c"), false),
            None
        );
    }

    #[test]
    fn deferred_start_stays_armed_after_stop_when_rating_is_owed() {
        // stop() clears deferred_start while state.owed_rating stays set across start_current()
        let restarted = empty(5, "song-a");
        assert_eq!(
            DeferredStart::carry_or_replace(None, restarted.clone(), true),
            Some(restarted)
        );
    }

    #[test]
    fn audio_source_classification_follows_priority_and_memory_replay() {
        let file = Path::new("track.flac");
        // local file beats download and audio cache ownership
        assert_eq!(
            classify_audio_source(Some(file), false, false, |_| true, |_| true, |_| true),
            AudioSource::YourFile
        );
        // download beats audio cache when not a local folder file
        assert_eq!(
            classify_audio_source(Some(file), false, false, |_| false, |_| true, |_| true),
            AudioSource::Download
        );
        // audio cache owns kept copies played from disk
        assert_eq!(
            classify_audio_source(Some(file), false, false, |_| false, |_| false, |_| true),
            AudioSource::CachedCopy
        );
        // any other local path falls back to the user's own file
        assert_eq!(
            classify_audio_source(Some(file), false, false, |_| false, |_| false, |_| false),
            AudioSource::YourFile
        );
        // streaming handoff or in-memory replay both report as cached copy
        assert_eq!(
            classify_audio_source(None, true, false, |_| false, |_| false, |_| false),
            AudioSource::CachedCopy
        );
        assert_eq!(
            classify_audio_source(None, false, true, |_| false, |_| false, |_| false),
            AudioSource::CachedCopy
        );
        assert_eq!(
            classify_audio_source(None, false, false, |_| false, |_| false, |_| false),
            AudioSource::Streaming
        );
    }

    #[test]
    fn serving_client_honours_refresh_override_including_explicit_none() {
        let both = ResolvedStream {
            client: Some("VISIONOS"),
            web_client: Some("WEB_REMIX"),
            ..Default::default()
        };
        assert_eq!(resolve_serving_client(&both, None), Some("VISIONOS"));
        assert_eq!(
            resolve_serving_client(&both, Some(Some("IOS_PRODUCER"))),
            Some("IOS_PRODUCER")
        );
        // an explicit Some(None) from a refresh must not fall back to the initial stream's client
        assert_eq!(resolve_serving_client(&both, Some(None)), None);

        let web_only = ResolvedStream {
            client: None,
            web_client: Some("WEB_REMIX"),
            ..Default::default()
        };
        assert_eq!(resolve_serving_client(&web_only, None), Some("WEB_REMIX"));
        assert_eq!(resolve_serving_client(&web_only, Some(None)), None);

        let unknown = ResolvedStream::default();
        assert_eq!(resolve_serving_client(&unknown, None), None);
        assert_eq!(
            resolve_serving_client(&unknown, Some(Some("VISIONOS"))),
            Some("VISIONOS")
        );
    }

    #[test]
    fn prefetch_delay_fires_immediately_near_track_end() {
        assert_eq!(prefetch_delay(10.0, 200.0), PREFETCH_DELAY);
        assert_eq!(prefetch_delay(187.9, 200.0), PREFETCH_DELAY);
        assert_eq!(prefetch_delay(188.0, 200.0), Duration::ZERO);
        assert_eq!(prefetch_delay(195.0, 200.0), Duration::ZERO);
        // Unknown duration keeps the 4 s settle delay.
        assert_eq!(prefetch_delay(0.0, 0.0), PREFETCH_DELAY);
    }

    #[test]
    fn autoplay_threshold_triggers_at_halfway_end_window_or_unknown_duration_heard() {
        // Normal 3-minute track: fires at 50% (90 s), not before.
        assert!(!autoplay_threshold_met(89.0, 180.0, 89.0));
        assert!(autoplay_threshold_met(90.0, 180.0, 10.0));
        // Long 10-minute track: 45 s window still fires past halfway, and short 40 s track fires immediately.
        assert!(autoplay_threshold_met(556.0, 600.0, 5.0));
        assert!(autoplay_threshold_met(0.0, 40.0, 0.0));
        // Unknown duration requires 30 s actually heard.
        assert!(!autoplay_threshold_met(50.0, 0.0, 29.9));
        assert!(autoplay_threshold_met(0.0, 0.0, 30.0));
    }

    #[test]
    fn take_matching_handle_guards_aborted_and_superseded_tasks() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let first = rt.spawn(std::future::pending::<()>());
        let first_h = first.abort_handle();
        let first_id = first_h.id();
        let second = rt.spawn(std::future::pending::<()>());
        let second_h = second.abort_handle();
        let second_id = second_h.id();

        let mut handles = HashMap::from([("v1".to_owned(), first_h)]);
        // Superseded entry rejects the older handle id without dropping the newer one.
        handles.insert("v1".to_owned(), second_h);
        assert!(!take_matching_handle(&mut handles, "v1", Some(first_id)));
        assert!(handles.contains_key("v1"));

        // Matching handle removes cleanly and a second check returns false.
        assert!(take_matching_handle(&mut handles, "v1", Some(second_id)));
        assert!(!handles.contains_key("v1"));
        assert!(!take_matching_handle(&mut handles, "v1", Some(second_id)));

        // A value carrying its handle comes back whole once it matches.
        let mut looking = HashMap::from([("v2".to_owned(), (first.abort_handle(), 7))]);
        assert!(take_matching(&mut looking, "v2", Some(second_id), |(h, _)| h).is_none());
        let taken = take_matching(&mut looking, "v2", Some(first_id), |(h, _)| h);
        assert_eq!(taken.map(|(_, n)| n), Some(7));
        assert!(looking.is_empty());

        first.abort();
        second.abort();
    }

    #[test]
    fn parses_plain_and_swap_prefetch_keys_distinctly() {
        assert_eq!(parse_prefetch_key("song1"), (None, "song1"));
        let key = swap_prefetch_key("vid1", "song1");
        assert_ne!(key, "song1");
        assert_eq!(parse_prefetch_key(&key), (Some("vid1"), "song1"));
    }

    #[test]
    fn tick_busy_stops_when_cast_buffering_or_mini_is_paused() {
        // casting stays busy while the receiver plays or Settings is visible
        assert!(tick_busy(TickBusy {
            casting: true,
            cast_playing: true,
            playing_now: true,
            ..Default::default()
        }));
        assert!(!tick_busy(TickBusy {
            casting: true,
            local_active: true,
            mini_open: true,
            ..Default::default()
        }));
        assert!(tick_busy(TickBusy {
            casting: true,
            settings_visible: true,
            ..Default::default()
        }));
        // local playback stays busy while active, filling or watching Settings
        assert!(tick_busy(TickBusy {
            local_active: true,
            playing_now: true,
            ..Default::default()
        }));
        assert!(tick_busy(TickBusy {
            filling: true,
            ..Default::default()
        }));
        assert!(!tick_busy(TickBusy {
            mini_open: true,
            ..Default::default()
        }));
        assert!(tick_busy(TickBusy {
            mini_open: true,
            playing_now: true,
            ..Default::default()
        }));
        assert!(tick_busy(TickBusy {
            settings_visible: true,
            ..Default::default()
        }));
        assert!(!tick_busy(TickBusy::default()));
    }
}
