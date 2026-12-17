//! The transport controls: play, pause, seek, skip, volume, speed, shuffle
//! and repeat, each a press of the player bar's or a shortcut's.

use std::rc::Rc;

use slint::ComponentHandle;

use crate::{
    Api as ApiGlobal,
    api::Track,
    app::{App, SPEEDS, session::Flush, window},
    cast::CastVolume,
};

/// A volume hotkey's step, out of 1, as Slint's `Volume.step`.
const VOLUME_STEP: f32 = 0.05;

/// Pressing previous later than this restarts the track instead.
const RESTART_AFTER_SECS: f64 = 3.0;

pub(super) enum CastStopMode {
    Pause,
    ParkIdle,
}

impl App {
    /// The user's Next: the song is chosen, so earlier failures no longer
    /// count towards the run that stops playback.
    pub(in crate::app) fn skip(self: &Rc<Self>) {
        self.flush_pending_radio();
        self.wake_from_sleep_fade();
        self.state.borrow_mut().playback.failures = 0;
        self.next(true);
    }

    /// Skips a song disliked or blocked, with autoplay's radio from it; with
    /// nothing else next, stops on it until a radio on its way lands.
    pub(in crate::app) fn skip_past(self: &Rc<Self>, id: &str) {
        self.flush_pending_radio();
        self.drop_autoplay_radio(id);
        let skips = (self.state.borrow().queue.peek_skip()).is_some_and(|t| t.id != id);
        if skips {
            self.skip();
            return;
        }
        {
            // The song still resolving would play on.
            let playback = &mut self.state.borrow_mut().playback;
            playback.generation += 1;
            playback.skip_waits = playback.extending.then_some(playback.generation);
        }
        self.stop();
    }

    pub(in crate::app) fn next(self: &Rc<Self>, user: bool) {
        self.advance(user, true);
    }

    /// Skips past a failed track without counting it against a sleep timer.
    pub(in crate::app) fn next_after_failure(self: &Rc<Self>) {
        self.advance(true, false);
    }

    fn advance(self: &Rc<Self>, user: bool, count_sleep: bool) {
        self.flush_pending_radio();
        let story = self.is_playing_story_soundtrack();
        let moved = self.state.borrow_mut().queue.advance(user).is_some();
        if moved {
            let keep = self.state.borrow().queue.current().map(|t| t.id.clone());
            self.cancel_prefetches(keep.as_deref());
            if !story {
                self.cancel_now_playing_scrobble();
            }
            if count_sleep {
                self.sleep_song_finished();
            }
            self.start_current();
            return;
        }
        if !story && self.state.borrow().settings.autoplay && !self.state.borrow().queue.is_empty()
        {
            // Short-circuit offline straight to local downloads even if online radio was exhausted.
            if crate::platform::network::offline() {
                self.queue_downloads_offline();
                if self.state.borrow_mut().queue.advance(true).is_some() {
                    if count_sleep {
                        self.sleep_song_finished();
                    }
                    self.start_current();
                    return;
                }
                self.stop();
                self.clear_song_sleep();
                return;
            }
            // The radio may still be loading; queue it and move on unless this seed was exhausted.
            let (seed, generation, exhausted) = {
                let state = self.state.borrow();
                let seed = state
                    .queue
                    .current()
                    .filter(|t| t.seeds_radio())
                    .map(|t| t.id.clone());
                let exhausted = seed.as_deref().is_some_and(|id| {
                    state.playback.exhausted_autoplay_seed.as_deref() == Some(id)
                });
                (seed, state.playback.generation, exhausted)
            };
            if exhausted {
                self.stop();
                self.clear_song_sleep();
                return;
            }
            if let Some(seed) = seed {
                let api = self.api.clone();
                let asked = seed.clone();
                self.spawn(
                    async move { api.track_radio(&asked).await },
                    move |app, result| {
                        // Something else started meanwhile. Not the queue's
                        // revision: the radio queued as the last track started
                        // may have just extended it.
                        if app.state.borrow().playback.generation != generation {
                            return;
                        }
                        // Failed, it may still move on to what that radio added.
                        match result {
                            Ok(tracks) => {
                                let before = app.state.borrow().queue.uid_mark();
                                app.append_unique(tracks);
                                let after = app.state.borrow().queue.uid_mark();
                                if after == before {
                                    app.state.borrow_mut().playback.exhausted_autoplay_seed =
                                        Some(seed);
                                }
                            }
                            Err(e) => {
                                log::warn!("autoplay radio failed: {e}");
                                app.queue_downloads_offline();
                            }
                        }
                        if app.state.borrow_mut().queue.advance(true).is_some() {
                            if count_sleep {
                                app.sleep_song_finished();
                            }
                            app.start_current();
                            return;
                        }
                        app.stop();
                        app.clear_song_sleep();
                    },
                );
                return;
            }
        }
        if !user {
            self.stop();
            self.clear_song_sleep();
        }
    }

    pub(in crate::app) fn previous(self: &Rc<Self>) {
        self.flush_pending_radio();
        let story = self.is_playing_story_soundtrack();
        if self.position() > RESTART_AFTER_SECS {
            self.wake_from_sleep_fade();
            self.state.borrow_mut().sponsor.clear_passed();
            self.move_to(0.0);
            if !self.is_casting()
                && self.state.borrow().playback.started
                && !self.player.is_paused()
            {
                self.check_sponsorblock(0.0);
            }
            // Starting over is a new play, as a replay through repeat-one is.
            if !story && self.state.borrow().playback.started {
                self.record_play();
            }
            return;
        }
        if self.state.borrow_mut().queue.back().is_some() {
            self.wake_from_sleep_fade();
            let keep = self.state.borrow().queue.current().map(|t| t.id.clone());
            self.cancel_prefetches(keep.as_deref());
            if !story {
                self.cancel_now_playing_scrobble();
            }
            self.state.borrow_mut().playback.failures = 0;
            self.start_current();
        }
    }

    pub(in crate::app) fn stop(self: &Rc<Self>) {
        self.teardown_playback(CastStopMode::Pause);
    }

    // clears timers, pending work, and active playback state shared by stop and sleep_at_end
    pub(super) fn teardown_playback(self: &Rc<Self>, cast_mode: CastStopMode) {
        let story = self.is_playing_story_soundtrack();
        self.clear_deferred();
        self.forget_guess();
        self.cancel_prefetches(None);
        self.cancel_stale_sponsorblock(false);
        let casting = self.is_casting();
        let reopening = !casting && {
            let state = self.state.borrow();
            state
                .queue
                .current()
                .is_some_and(|t| state.playback.reopening(&t.id))
        };
        if !story {
            if reopening {
                self.pause_now_playing_scrobble();
            } else {
                self.cancel_now_playing_scrobble();
            }
        }
        self.sponsor_timer.stop();
        self.sponsor_undo.set(None);
        self.forget_carry_on();
        // flush the final partial tick before clearing started and stopping output
        let sounding = if casting {
            self.is_casting_playing()
        } else {
            self.state.borrow().playback.started
        };
        if sounding && !story {
            self.listened(self.position());
        }
        {
            let playback = &mut self.state.borrow_mut().playback;
            playback.started = false;
            playback.playing_item_id = 0;
            playback.playing_from_memory_copy = false;
            playback.prune_refreshed_clients();
        }
        if casting {
            match cast_mode {
                CastStopMode::Pause => self.cast_stop_playback(),
                // the caller parks it once it knows where the next song starts
                CastStopMode::ParkIdle => {}
            }
        } else {
            self.player.stop();
            self.player.set_paused(true);
            if let Some(resolve) = self.stream_resolve.take() {
                resolve.abort();
            }
        }
        let ui = self.ui();
        self.show_playing(false);
        self.show_loading(false);
        self.report_playback();
        if !story {
            self.report_watchtime(if reopening { Flush::Now } else { Flush::Last });
            if !window::is_shown(&ui) {
                self.save_replay_on_hide();
            }
        }
        self.refresh_stats();
    }

    pub(in crate::app) fn toggle_play(self: &Rc<Self>) {
        if !self.ui().get_has_track() {
            return;
        }
        if self.stopped() {
            // Replay the current track after it stopped at the queue's end.
            self.wake_from_sleep_fade();
            self.state.borrow_mut().current_chosen();
            self.start_current();
            return;
        }
        self.set_paused(!self.is_paused());
    }

    pub(in crate::app) fn is_paused(&self) -> bool {
        if self.is_casting() {
            !self.ui().global::<ApiGlobal>().get_is_playing()
        } else {
            self.player.is_paused()
        }
    }

    pub(in crate::app) fn is_playing_active(&self) -> bool {
        if self.is_casting() {
            self.is_casting_playing()
        } else {
            self.state.borrow().playback.started && !self.player.is_paused()
        }
    }

    // unlike `is_playing_active`, a local stall while buffering doesn't count
    pub(in crate::app) fn is_playing_now(&self) -> bool {
        if self.is_casting() {
            self.is_casting_playing()
        } else {
            self.state.borrow().playback.started
                && !self.player.is_paused()
                && !self.player.is_buffering()
        }
    }

    /// Whether nothing is loaded for the track shown, as after a restart or
    /// once the queue has played out.
    pub(in crate::app) fn stopped(&self) -> bool {
        if self.is_casting() {
            self.cast_stopped()
        } else {
            !self.state.borrow().playback.started && !self.ui().get_np_loading()
        }
    }

    pub(in crate::app) fn set_paused(self: &Rc<Self>, paused: bool) {
        self.set_paused_internal(paused, true);
    }

    pub(super) fn set_paused_internal(self: &Rc<Self>, paused: bool, user: bool) {
        if user {
            self.note_story_user_play_or_pause();
        }
        if !paused {
            self.wake_from_sleep_fade();
        }
        if self.is_casting() {
            self.cast_set_paused(paused);
            return;
        }
        let story = self.is_playing_story_soundtrack();
        self.player.set_paused(paused);
        self.show_playing(!paused);
        self.report_playback();
        if !story {
            self.scrobble_paused(paused);
        }
        if paused {
            self.deferred_timer.stop();
            // Open lyrics must not stall on a spinner if paused before first sound.
            let load_open_lyrics = !story && self.lyrics_visible(&self.ui()) && {
                let mut deferred = self.deferred_start.borrow_mut();
                if let Some(d) = deferred.as_mut()
                    && d.lyrics
                {
                    d.lyrics = false;
                    true
                } else {
                    false
                }
            };
            if load_open_lyrics {
                self.load_lyrics();
            }
            if !story {
                self.load_related();
            }
            self.prefetch_timer.stop();
            self.sponsor_timer.stop();
            // Tick listening first so the last 0-250 ms isn't lost on pause.
            if !story {
                if self.state.borrow().playback.started {
                    self.listened(self.position());
                }
                self.forget_carry_on();
                self.flush_stopped();
            }
            // Helpers stay warm: their idle timers and the hidden trim drop them.
        } else if !story {
            let (deferred_gen, deferred_motion) = self
                .deferred_start
                .borrow()
                .as_ref()
                .map_or((None, false), |d| (Some(d.generation), d.motion));
            if let Some(generation) = deferred_gen {
                self.arm_deferred_timer(generation, super::DEFERRED_FALLBACK);
            }
            if self.state.borrow().playback.started {
                if self.prefetch_pending.borrow_mut().take().is_some() {
                    self.schedule_prefetch_next();
                } else {
                    self.prefetch_sung();
                }
                self.load_replays();
            }
            if !deferred_motion && !self.motion_busy() {
                self.refresh_motion();
            }
            self.arm_sponsor_timer(self.position());
        }
        if self.story_soundtrack_active() {
            self.sync_story_soundtrack_ui();
        }
        self.refresh_stats();
    }

    /// Once the sound stops, local or on Cast: closes the watch-time span,
    /// keeps a long track's place and saves Replay if the window is hidden.
    pub(super) fn flush_stopped(self: &Rc<Self>) {
        self.report_watchtime(Flush::Now);
        if self.keep_place() {
            self.persist_soon();
        }
        if !window::is_shown(&self.ui()) {
            self.save_replay_on_hide();
        }
    }

    /// Relative jump in song seconds, used for podcast -15 s / +30 s controls.
    pub(in crate::app) fn skip_by(self: &Rc<Self>, delta: f64) {
        self.seek_to(self.position() + delta);
    }

    /// Seeks to `fraction` of the song, as the seek bars give it.
    pub(in crate::app) fn seek_fraction(self: &Rc<Self>, fraction: f32) {
        let duration = self.state.borrow().playback.duration;
        self.seek_to(f64::from(fraction) * duration);
    }

    /// User-driven seek, pruning SponsorBlock's passed segments before `secs`.
    pub(in crate::app) fn seek_to(self: &Rc<Self>, secs: f64) {
        let secs = self.clamp_position(secs);
        self.state.borrow_mut().sponsor.sought(secs);
        self.move_to(secs);
    }

    /// Loops the song from `start` to `end` seconds, either below zero when unset;
    /// the engine loops once there's an end, from the song's start without a start.
    pub(in crate::app) fn set_loop(&self, start: f32, end: f32) {
        // a receiver can't lap, so a menu left open across a cast can't set one
        if (start >= 0.0 || end >= 0.0) && self.casting.borrow().is_some() {
            return;
        }
        let ui = self.ui();
        ui.set_loop_start(start);
        ui.set_loop_end(end);
        if end >= 0.0 {
            // Skipping a segment would fight the loop, so it waits till it's cleared.
            self.sponsor_timer.stop();
        }
        self.player
            .set_loop((end >= 0.0).then(|| (f64::from(start.max(0.0)), f64::from(end))));
    }

    pub(in crate::app) fn looping(&self) -> bool {
        self.ui().get_loop_end() >= 0.0
    }

    /// Moves playback to `secs` without altering SponsorBlock's `passed` set (skip & Undo).
    pub(in crate::app) fn move_to(self: &Rc<Self>, secs: f64) {
        if self.is_casting() {
            self.cast_seek(secs);
            return;
        }
        let secs = self.clamp_position(secs);
        let stopped = self.stopped();
        {
            // Until the song sounds, the player may hold nothing to seek in
            // (the engine drops a seek before the load), so it starts here.
            let mut state = self.state.borrow_mut();
            if !state.playback.started
                && let Some(id) = state.queue.current().map(|t| t.id.clone())
            {
                state.playback.resume = Some((id, secs));
            }
        }
        if !stopped {
            self.player.seek(secs);
        }
        if self.player.is_paused() {
            self.sought_while_paused(secs);
        }
        // Shows where the engine lands, and queues the next track near the end.
        self.wake_tick();
        self.ui().set_np_position(secs as f32);
        self.show_lyric_line(secs);
        self.update_active_chapter(secs);
        self.report_playback_at(secs);
        self.arm_sponsor_timer(secs);
    }

    fn clamp_position(&self, secs: f64) -> f64 {
        clamped_seek(secs, self.state.borrow().playback.duration)
    }

    /// Plays music, and shows without their own, at the speed Settings lists
    /// at `index`.
    pub(in crate::app) fn set_speed(&self, index: usize) {
        let Some(&speed) = SPEEDS.get(index) else {
            return;
        };
        self.update_settings(|s| s.speed = speed);
        self.speed_changed();
    }

    /// Plays every episode of the playing one's show at the speed Settings
    /// lists at `index`; Settings' own speed leaves the show to follow it.
    pub(in crate::app) fn set_show_speed(self: &Rc<Self>, index: usize) {
        let Some(&speed) = SPEEDS.get(index) else {
            return;
        };
        let changed = {
            let state = &mut *self.state.borrow_mut();
            let Some(show) = state.queue.current().and_then(Track::show) else {
                return;
            };
            let own = (speed != state.settings.speed).then_some(speed);
            state.episodes.set_speed(show, own)
        };
        if changed {
            self.speed_changed();
            self.persist_soon();
        }
    }

    /// Plays at the current track's speed, which a song or episode starting
    /// may change.
    pub(in crate::app) fn apply_speed(&self) {
        let speed = self.state.borrow().speed();
        self.player.set_speed(speed);
        let index = SPEEDS.iter().position(|&s| s == speed);
        self.ui().set_np_speed(index.map_or(-1, |i| i as i32));
    }

    pub(in crate::app) fn speed_changed(&self) {
        self.apply_speed();
        // The overlay and Discord show clock time, which the speed scales.
        let track = self.state.borrow().queue.current().cloned();
        if let Some(track) = track {
            self.show_media_track(&track);
        }
        self.report_playback();
        self.refresh_stats();
    }

    pub(in crate::app) fn step_volume(&self, up: bool) {
        let step = if up { VOLUME_STEP } else { -VOLUME_STEP };
        let current = if self.is_casting() {
            self.cast_volume()
                .map_or_else(|| self.ui().get_volume(), |v| v.level as f32)
        } else {
            self.state.borrow().settings.volume
        };
        self.set_volume(current + step, true);
    }

    /// Clamped to 0..=1, as a step past either end asks for the end; `committed`
    /// stays false mid-drag so a Cast device isn't flooded with volume changes.
    pub(in crate::app) fn set_volume(&self, volume: f32, committed: bool) {
        let volume = volume.clamp(0.0, 1.0);
        if self.is_casting() {
            self.set_cast_volume(
                CastVolume {
                    level: f64::from(volume),
                    muted: false,
                },
                committed,
            );
            return;
        }
        self.player.set_volume(volume);
        let story_active = {
            let mut state = self.state.borrow_mut();
            state.settings.volume = volume;
            state.settings.muted = false;
            state.story_mute_override = None;
            state.story_soundtrack.is_some()
        };
        let ui = self.ui();
        ui.set_volume(volume);
        ui.set_muted(false);
        self.sync_mini_volume(volume, false);
        if story_active {
            self.sync_story_soundtrack_ui();
        }
    }

    pub(in crate::app) fn toggle_mute(&self) {
        if self.is_casting() {
            let current = self.cast_volume().unwrap_or_else(|| {
                let ui = self.ui();
                CastVolume {
                    level: f64::from(ui.get_volume()),
                    muted: ui.get_muted(),
                }
            });
            self.set_cast_volume(
                CastVolume {
                    level: current.level,
                    muted: !current.muted,
                },
                true,
            );
            return;
        }
        let (muted, volume, story_active) = {
            let mut state = self.state.borrow_mut();
            state.settings.muted = !state.settings.muted;
            state.story_mute_override = None;
            (
                state.settings.muted,
                state.settings.volume,
                state.story_soundtrack.is_some(),
            )
        };
        self.player.set_volume(if muted { 0.0 } else { volume });
        self.ui().set_muted(muted);
        self.sync_mini_volume(volume, muted);
        if story_active {
            self.sync_story_soundtrack_ui();
        }
    }

    /// Cycles the shuffle button: off, shuffle, Smart Shuffle.
    pub(in crate::app) fn toggle_shuffle(self: &Rc<Self>) {
        let next = match self.shuffle_modes() {
            (false, _) => (true, false),
            (true, false) => (true, true),
            (true, true) => (false, false),
        };
        self.set_shuffle_modes(next);
    }

    /// Windows' shuffle switch: on keeps Smart Shuffle as it is.
    pub(in crate::app) fn set_shuffle(self: &Rc<Self>, on: bool) {
        let (_, smart) = self.shuffle_modes();
        self.set_shuffle_modes((on, on && smart));
    }

    fn shuffle_modes(&self) -> (bool, bool) {
        let settings = &self.state.borrow().settings;
        (settings.shuffle, settings.smart_shuffle)
    }

    fn set_shuffle_modes(self: &Rc<Self>, (shuffle, smart): (bool, bool)) {
        if self.shuffle_modes() == (shuffle, smart) {
            return;
        }
        let story = {
            let mut state = self.state.borrow_mut();
            if let Some(super::story::StorySoundtrack::Saved(saved)) = &mut state.story_soundtrack {
                if !smart {
                    saved.queue.remove_recommended();
                }
                saved.queue.set_shuffle(shuffle);
                true
            } else {
                if !smart {
                    state.queue.remove_recommended();
                    state.smart.reset();
                }
                state.queue.set_shuffle(shuffle);
                false
            }
        };
        self.update_settings(|s| {
            s.set_shuffle(shuffle);
            s.smart_shuffle = smart;
        });
        if !story {
            self.refresh_queue();
            self.prefetch_next();
        }
    }

    pub(in crate::app) fn cycle_repeat(self: &Rc<Self>) {
        let next = {
            let state = self.state.borrow();
            let current = match &state.story_soundtrack {
                Some(super::story::StorySoundtrack::Saved(saved)) => saved.queue.repeat,
                _ => state.queue.repeat,
            };
            current.next()
        };
        self.set_repeat(next);
    }

    pub(in crate::app) fn set_repeat(self: &Rc<Self>, repeat: crate::queue::Repeat) {
        let (changed, story) = {
            let mut state = self.state.borrow_mut();
            if let Some(super::story::StorySoundtrack::Saved(saved)) = &mut state.story_soundtrack {
                (
                    std::mem::replace(&mut saved.queue.repeat, repeat) != repeat,
                    true,
                )
            } else {
                (
                    std::mem::replace(&mut state.queue.repeat, repeat) != repeat,
                    false,
                )
            }
        };
        if !changed {
            return;
        }
        self.update_settings(|s| s.repeat = repeat.index());
        if !story {
            self.prefetch_next();
        }
    }
}

/// Clamps a target seek timestamp into `[0, duration - 0.5]` when duration is known.
pub(super) fn clamped_seek(secs: f64, duration: f64) -> f64 {
    if duration > 0.0 {
        secs.clamp(0.0, (duration - 0.5).max(0.0))
    } else {
        secs.max(0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn episode_skip_by_clamps_within_episode_bounds() {
        // -15 s near the start clamps to 0.
        assert_eq!(clamped_seek(8.0 - 15.0, 1800.0), 0.0);
        // Mid-episode -15 s and +30 s move exact deltas.
        assert_eq!(clamped_seek(120.0 - 15.0, 1800.0), 105.0);
        assert_eq!(clamped_seek(120.0 + 30.0, 1800.0), 150.0);
        // +30 s near the end clamps to half a second before duration.
        assert_eq!(clamped_seek(1790.0 + 30.0, 1800.0), 1799.5);
        // Unknown duration still clamps negative values at 0.
        assert_eq!(clamped_seek(5.0 - 15.0, 0.0), 0.0);
        assert_eq!(clamped_seek(5.0 + 30.0, 0.0), 35.0);
    }
}
