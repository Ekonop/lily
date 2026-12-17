//! Isolated Replay Story soundtrack playback: stashes the user's real queue
//! and playback state while the story runs, then restores them cleanly on close.

use std::{collections::HashSet, rc::Rc};

use slint::{ComponentHandle, SharedString};

use super::smart_shuffle::Smart;
use crate::{
    Api as ApiGlobal,
    api::Track,
    app::{App, session::Flush},
    audio_cache::AudioCache,
    platform::network,
    queue::{Queue, Repeat},
};

/// Active Replay Story soundtrack session, either adopting the playing track or isolating its own queue.
pub(in crate::app) enum StorySoundtrack {
    Adopted { track_id: String },
    Saved(Box<SavedSoundtrack>),
}

/// Snapshot of the user's queue and playback state held while Replay plays its temporary soundtrack.
pub(in crate::app) struct SavedSoundtrack {
    pub(in crate::app) queue: Queue<Track>,
    position: f64,
    duration: f64,
    was_playing: bool,
    was_play_recorded: bool,
    loop_a: f32,
    loop_b: f32,
    smart_seed: Smart,
    picked: String,
    failed_ids: HashSet<String>,
    paused_for_background: bool,
    sleep_timer_fired: bool,
}

/// Deduplicates `candidates` by track ID and drops any track excluded by user filters.
fn filter_story_candidates(
    candidates: Vec<Track>,
    leaves_out: impl Fn(&Track) -> bool,
) -> Vec<Track> {
    let mut seen = HashSet::with_capacity(candidates.len());
    candidates
        .into_iter()
        .filter(|t| !t.id.is_empty() && seen.insert(t.id.clone()) && !leaves_out(t))
        .collect()
}

/// Restricts soundtrack candidates to locally available audio when offline or metered while idle.
fn select_story_candidates(
    allowed: Vec<Track>,
    offline: bool,
    metered: bool,
    playing: bool,
    plays_offline: impl Fn(&Track) -> bool,
) -> Vec<Track> {
    if offline || (metered && !playing) {
        allowed.into_iter().filter(plays_offline).collect()
    } else {
        allowed
    }
}

/// True when an active Replay soundtrack is playing and not muted.
fn story_audible(
    active: bool,
    playing: bool,
    mute_override: Option<bool>,
    settings_muted: bool,
) -> bool {
    active && playing && !mute_override.unwrap_or(settings_muted)
}

/// Next candidate index in the temporary soundtrack queue that has not failed yet.
fn next_unfailed_index(
    queue: &Queue<Track>,
    failed: &HashSet<String>,
    offline: bool,
    plays_offline: impl Fn(&Track) -> bool,
) -> Option<usize> {
    queue.next_matching(|t| !failed.contains(&t.id) && (!offline || plays_offline(t)))
}

/// Whether restoring a saved soundtrack should resume playback automatically.
fn should_resume_after_story(resume: bool, saved: &SavedSoundtrack) -> bool {
    resume && saved.was_playing && !saved.sleep_timer_fired
}

impl App {
    /// True while a Replay soundtrack is active, whether adopted or temporary.
    pub(in crate::app) fn story_soundtrack_active(&self) -> bool {
        self.state.borrow().story_soundtrack.is_some()
    }

    /// True only while Replay owns a temporary isolated soundtrack queue.
    pub(in crate::app) fn is_playing_story_soundtrack(&self) -> bool {
        self.state.borrow().is_playing_story_soundtrack()
    }

    /// True when the Replay soundtrack is silent (muted, paused, or inactive).
    pub(in crate::app) fn story_soundtrack_muted(&self) -> bool {
        let (active, mute_override, settings_muted) = {
            let state = self.state.borrow();
            (
                state.story_soundtrack.is_some(),
                state.story_mute_override,
                state.settings.muted,
            )
        };
        let playing = !self.stopped() && !self.is_paused();
        !story_audible(active, playing, mute_override, settings_muted)
    }

    /// Starts Replay's soundtrack from `candidates`, stashing the active queue to restore on close.
    pub(in crate::app) fn begin_story_soundtrack(self: &Rc<Self>, candidates: Vec<Track>) -> bool {
        if self.is_casting() || self.casting.borrow().is_some() {
            return false;
        }
        if self.story_soundtrack_active() {
            return true;
        }
        let allowed = {
            let state = self.state.borrow();
            filter_story_candidates(candidates, |t| state.leaves_out(t))
        };
        let playing_now = !self.stopped() && !self.is_paused();
        if allowed
            .first()
            .is_some_and(|first| self.adopt_story_track(playing_now, &first.id))
        {
            return true;
        }
        let cache = AudioCache::default();
        let candidates = select_story_candidates(
            allowed,
            network::offline(),
            network::metered(),
            playing_now,
            |t| self.held_stream(&t.id).is_some() || self.plays_offline(t, &cache),
        );
        let Some(lead) = candidates.first().cloned() else {
            return false;
        };
        if self.adopt_story_track(playing_now, &lead.id) {
            return true;
        }

        // Flush the outgoing user track and real session before Replay takes over the queue.
        let was_playing = self.ui().global::<ApiGlobal>().get_is_playing() && !self.stopped();
        let position = self.position();
        if self.is_playing_active() {
            let _ = self.record_listened(position);
        }
        if self.state.borrow().playback.started {
            self.pause_now_playing_scrobble();
            self.report_watchtime(Flush::Now);
        }
        self.save_session_now();

        let ui = self.ui();
        let (loop_a, loop_b) = (ui.get_loop_start(), ui.get_loop_end());
        let muted = {
            let mut state = self.state.borrow_mut();
            let was_play_recorded = state.playback.started
                || state.playback.play_recorded == Some(state.playback.generation);
            let duration = state.playback.duration;
            let picked = std::mem::take(&mut state.playback.picked);
            let smart_seed = std::mem::take(&mut state.smart);
            let mut temp_queue = Queue::new();
            // Temporary soundtrack always cycles candidates rather than honouring Repeat::One.
            temp_queue.repeat = Repeat::All;
            temp_queue.set(candidates, 0, false);
            let saved_queue = std::mem::replace(&mut state.queue, temp_queue);
            state.playback.force_free = None;
            state.playback.skip_waits = None;
            state.playback.reopen = None;
            state.playback.resume = None;
            state.playback.failures = 0;
            state.playback.forget_queued();
            state.story_soundtrack = Some(StorySoundtrack::Saved(Box::new(SavedSoundtrack {
                queue: saved_queue,
                position,
                duration,
                was_playing,
                was_play_recorded,
                loop_a,
                loop_b,
                smart_seed,
                picked,
                failed_ids: HashSet::new(),
                paused_for_background: false,
                sleep_timer_fired: false,
            })));
            state.settings.muted
        };

        self.drop_queue_work();
        self.set_loop(-1.0, -1.0);

        if muted {
            // Load paused without fetching audio until the user unmutes the story soundtrack.
            self.stop();
            self.state.borrow_mut().playback.duration = lead.seconds();
            self.apply_speed();
            self.present_as(&lead, 0.0, false);
            self.show_loading(false);
            ui.set_np_quality(SharedString::new());
            ui.set_np_premium(false);
            self.report_playback_at(0.0);
        } else {
            self.start_current();
        }
        self.sync_story_soundtrack_ui();
        true
    }

    /// Toggles soundtrack audibility: mutes an adopted track without pausing, or pauses a saved soundtrack.
    pub(in crate::app) fn toggle_story_soundtrack_mute(self: &Rc<Self>) {
        let kind = {
            let state = self.state.borrow();
            match &state.story_soundtrack {
                Some(StorySoundtrack::Adopted { track_id }) => Some(Some(track_id.clone())),
                Some(StorySoundtrack::Saved(_)) => Some(None),
                None => None,
            }
        };
        let Some(adopted) = kind else {
            return;
        };
        let muted_now = self.story_soundtrack_muted();
        if let Some(track_id) = adopted {
            log::debug!("toggling Replay soundtrack mute for adopted track {track_id}");
            if !muted_now {
                self.set_story_mute_override(true);
            } else {
                self.set_story_mute_override(false);
                if self.stopped() {
                    self.start_current();
                } else if self.is_paused() {
                    self.set_paused(false);
                }
            }
        } else if !muted_now {
            self.set_paused(true);
        } else {
            let effectively_muted = {
                let state = self.state.borrow();
                state.story_mute_override.unwrap_or(state.settings.muted)
            };
            if effectively_muted {
                self.set_story_mute_override(false);
            }
            if self.stopped() {
                self.start_current();
            } else if self.is_paused() {
                self.set_paused(false);
            }
        }
        self.sync_story_soundtrack_ui();
    }

    /// Stops Replay's soundtrack and restores the stashed user queue and playback state.
    pub(in crate::app) fn end_story_soundtrack(self: &Rc<Self>, resume: bool) {
        let is_saved = {
            let state = self.state.borrow();
            match &state.story_soundtrack {
                Some(StorySoundtrack::Saved(_)) => true,
                Some(StorySoundtrack::Adopted { .. }) => false,
                None => return,
            }
        };
        if !is_saved {
            self.cancel_story_soundtrack();
            return;
        }
        // Keep `Saved` armed while stopping so listening, scrobbling, and episode state stay untouched.
        self.stop();
        if let Some(StorySoundtrack::Saved(saved)) = self.take_story_soundtrack() {
            self.restore_saved_soundtrack(*saved, resume);
        }
        self.sync_story_soundtrack_ui();
    }

    /// Drops soundtrack ownership without restoring the stashed queue when external playback takes over.
    pub(in crate::app) fn cancel_story_soundtrack(&self) {
        let Some(active) = self.take_story_soundtrack() else {
            return;
        };
        // The temporary queue becomes the user's, so it takes back their repeat mode.
        if let StorySoundtrack::Saved(saved) = active {
            self.state.borrow_mut().queue.repeat = saved.queue.repeat;
        }
        self.sync_story_soundtrack_ui();
    }

    /// Takes the soundtrack, putting back the user's own volume if Replay overrode their mute.
    fn take_story_soundtrack(&self) -> Option<StorySoundtrack> {
        let mut state = self.state.borrow_mut();
        if state.story_mute_override.take().is_some() {
            let (muted, volume) = (state.settings.muted, state.settings.volume);
            self.player.set_volume(if muted { 0.0 } else { volume });
        }
        state.story_soundtrack.take()
    }

    /// Lets the story play over the song already playing; true when `id` is that song.
    fn adopt_story_track(&self, playing: bool, id: &str) -> bool {
        if !(playing && self.is_current(id)) {
            return false;
        }
        self.state.borrow_mut().story_soundtrack = Some(StorySoundtrack::Adopted {
            track_id: id.to_owned(),
        });
        self.sync_story_soundtrack_ui();
        true
    }

    /// Drops everything tied to the outgoing queue as Replay swaps it.
    fn drop_queue_work(self: &Rc<Self>) {
        self.clear_deferred();
        self.forget_guess();
        self.cancel_prefetches(None);
        self.player.clear_next();
        self.sponsor_timer.stop();
        self.sponsor_undo.set(None);
        self.forget_carry_on();
        // The swapped-in queue can share the shown one's revision.
        self.queue_shown.set(None);
    }

    /// Pauses a temporary soundtrack while hidden and resumes on restore unless paused by the user or sleep timer.
    pub(in crate::app) fn set_story_soundtrack_backgrounded(self: &Rc<Self>, hidden: bool) {
        if hidden {
            let should_pause = !self.stopped() && !self.is_paused() && {
                let mut state = self.state.borrow_mut();
                if let Some(StorySoundtrack::Saved(saved)) = &mut state.story_soundtrack {
                    saved.paused_for_background = true;
                    true
                } else {
                    false
                }
            };
            if should_pause {
                self.set_paused_internal(true, false);
                self.sync_story_soundtrack_ui();
            }
        } else {
            let should_resume = {
                let mut state = self.state.borrow_mut();
                if let Some(StorySoundtrack::Saved(saved)) = &mut state.story_soundtrack
                    && saved.paused_for_background
                {
                    saved.paused_for_background = false;
                    !saved.sleep_timer_fired
                } else {
                    false
                }
            };
            if should_resume && self.is_paused() {
                self.set_paused_internal(false, false);
                self.sync_story_soundtrack_ui();
            }
        }
    }

    /// Clears background-resume intent when the user pauses or resumes manually (including via SMTC).
    pub(super) fn note_story_user_play_or_pause(&self) {
        let mut state = self.state.borrow_mut();
        if let Some(StorySoundtrack::Saved(saved)) = &mut state.story_soundtrack {
            saved.paused_for_background = false;
        }
    }

    /// Marks that a timed sleep timer fired during Replay so closing leaves the restored track paused.
    pub(super) fn note_story_sleep_timer_fired(&self) {
        let mut state = self.state.borrow_mut();
        if let Some(StorySoundtrack::Saved(saved)) = &mut state.story_soundtrack {
            saved.sleep_timer_fired = true;
            saved.paused_for_background = false;
        }
    }

    /// Appends playlist continuation tracks onto the stashed user queue while Replay holds the active queue.
    pub(in crate::app) fn append_to_saved_soundtrack_queue(&self, tracks: Vec<Track>) -> bool {
        let mut state = self.state.borrow_mut();
        if let Some(StorySoundtrack::Saved(saved)) = &mut state.story_soundtrack {
            saved.queue.extend(tracks);
            true
        } else {
            false
        }
    }

    /// Silently advances past a failed soundtrack candidate, stopping cleanly once none remain.
    pub(super) fn story_soundtrack_track_failed(self: &Rc<Self>) -> bool {
        if !self.is_playing_story_soundtrack() {
            return false;
        }
        let offline = network::offline();
        let cache = AudioCache::default();
        {
            let mut guard = self.state.borrow_mut();
            let state = &mut *guard;
            if let (Some(StorySoundtrack::Saved(saved)), Some(current)) =
                (&mut state.story_soundtrack, state.queue.current())
            {
                saved.failed_ids.insert(current.id.clone());
            }
        }
        // Shared, as `plays_offline` borrows the state too.
        let next_index = {
            let state = self.state.borrow();
            match &state.story_soundtrack {
                Some(StorySoundtrack::Saved(saved)) => {
                    next_unfailed_index(&state.queue, &saved.failed_ids, offline, |t| {
                        self.plays_offline(t, &cache)
                    })
                }
                _ => None,
            }
        };
        if let Some(at) = next_index {
            self.state.borrow_mut().queue.jump(at);
            self.start_current();
        } else {
            self.stop();
        }
        self.sync_story_soundtrack_ui();
        true
    }

    fn set_story_mute_override(&self, muted: bool) {
        let volume = {
            let mut state = self.state.borrow_mut();
            state.story_mute_override = Some(muted);
            state.settings.volume
        };
        self.player.set_volume(if muted { 0.0 } else { volume });
    }

    fn restore_saved_soundtrack(self: &Rc<Self>, saved: SavedSoundtrack, resume: bool) {
        self.drop_queue_work();

        let should_resume = should_resume_after_story(resume, &saved);
        let restored = {
            let mut state = self.state.borrow_mut();
            state.queue = saved.queue;
            state.smart = saved.smart_seed;
            state.playback.picked = saved.picked;
            state.playback.force_free = None;
            state.playback.skip_waits = None;
            state.playback.reopen = None;
            state.playback.failures = 0;
            state.playback.forget_queued();
            state.playback.generation += 1;
            let track = state.queue.current().cloned();
            if let Some(track) = &track {
                state.playback.resume = Some((track.id.clone(), saved.position));
                state.playback.duration = saved.duration;
                if saved.was_play_recorded {
                    state.playback.play_recorded = Some(state.playback.generation);
                }
            } else {
                state.playback.resume = None;
                state.playback.duration = 0.0;
                state.playback.play_recorded = None;
            }
            track
        };

        if let Some(track) = restored {
            if should_resume {
                self.start_current();
                if saved.loop_a >= 0.0 || saved.loop_b >= 0.0 {
                    self.set_loop(saved.loop_a, saved.loop_b);
                }
            } else {
                self.apply_speed();
                self.present_as(&track, saved.position, false);
                self.show_loading(false);
                let ui = self.ui();
                ui.set_np_quality(SharedString::new());
                ui.set_np_premium(false);
                if saved.loop_a >= 0.0 || saved.loop_b >= 0.0 {
                    self.set_loop(saved.loop_a, saved.loop_b);
                }
                self.report_playback_at(saved.position);
            }
            self.persist_soon();
        } else {
            self.set_loop(-1.0, -1.0);
            let ui = self.ui();
            ui.set_has_track(false);
            ui.set_np_title(SharedString::new());
            ui.set_np_artists(SharedString::new());
            ui.set_np_has_artist(false);
            ui.set_np_has_album(false);
            ui.set_np_podcast(false);
            ui.set_np_duration(0.0);
            ui.set_np_position(0.0);
            ui.set_np_buffered(0.0);
            ui.set_np_quality(SharedString::new());
            ui.set_np_premium(false);
            ui.set_np_art(slint::Image::default());
            let api = ui.global::<ApiGlobal>();
            api.set_playing_id(SharedString::new());
            api.set_playing_rating(0);
            api.set_playing_local(false);
            api.set_playing_downloaded(false);
            self.stop_motion();
            self.show_playing(false);
            self.refresh_queue();
            self.apply_speed();
            self.clear_media_controls();
            self.update_presence();
            self.sync_mini();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: &str) -> Track {
        Track {
            id: id.into(),
            title: format!("Song {id}"),
            ..Default::default()
        }
    }

    fn saved_snapshot(was_playing: bool, sleep_timer_fired: bool) -> SavedSoundtrack {
        SavedSoundtrack {
            queue: Queue::new(),
            position: 42.0,
            duration: 210.0,
            was_playing,
            was_play_recorded: true,
            loop_a: -1.0,
            loop_b: -1.0,
            smart_seed: Smart::default(),
            picked: String::new(),
            failed_ids: HashSet::new(),
            paused_for_background: false,
            sleep_timer_fired,
        }
    }

    #[test]
    fn filters_duplicates_empty_ids_and_excluded_candidates_in_order() {
        let input = vec![
            track(""),
            track("a"),
            track("blocked"),
            track("a"),
            track("b"),
            track("c"),
            track("b"),
        ];
        let filtered = filter_story_candidates(input, |t| t.id == "blocked");
        let ids: Vec<&str> = filtered.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c"]);
    }

    #[test]
    fn offline_and_metered_while_idle_keep_only_local_candidates() {
        let allowed = vec![track("remote"), track("local_a"), track("local_b")];
        let is_local = |t: &Track| t.id.starts_with("local_");

        // Offline filters to locally playable candidates even if playback was active.
        let offline = select_story_candidates(allowed.clone(), true, false, true, is_local);
        assert_eq!(
            offline.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["local_a", "local_b"]
        );

        // Metered while idle also restricts to locally playable candidates.
        let metered_idle = select_story_candidates(allowed.clone(), false, true, false, is_local);
        assert_eq!(
            metered_idle
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            ["local_a", "local_b"]
        );

        // Metered while already playing and online unmetered both allow streaming candidates.
        let metered_playing = select_story_candidates(allowed.clone(), false, true, true, is_local);
        assert_eq!(metered_playing.len(), 3);
        let online = select_story_candidates(allowed, false, false, false, is_local);
        assert_eq!(online.len(), 3);
    }

    #[test]
    fn soundtrack_audibility_respects_active_playing_and_mute_override() {
        assert!(!story_audible(false, true, None, false));
        assert!(!story_audible(true, false, None, false));
        assert!(story_audible(true, true, None, false));
        assert!(!story_audible(true, true, None, true));
        // Override beats the user's global mute setting without modifying it.
        assert!(story_audible(true, true, Some(false), true));
        assert!(!story_audible(true, true, Some(true), false));
    }

    #[test]
    fn silent_failure_advance_skips_failed_and_stops_when_all_fail_or_offline() {
        let mut queue = Queue::new();
        queue.repeat = Repeat::All;
        queue.set(vec![track("a"), track("b"), track("c")], 0, false);

        let mut failed = HashSet::from(["a".to_owned()]);
        assert_eq!(
            next_unfailed_index(&queue, &failed, false, |_| false),
            Some(1)
        );

        // Offline skips remote candidates and lands on the only locally cached candidate.
        assert_eq!(
            next_unfailed_index(&queue, &failed, true, |t| t.id == "c"),
            Some(2)
        );
        assert_eq!(next_unfailed_index(&queue, &failed, true, |_| false), None);

        // Failing every remaining candidate yields None so playback stops quietly.
        failed.insert("b".to_owned());
        failed.insert("c".to_owned());
        assert_eq!(next_unfailed_index(&queue, &failed, false, |_| true), None);
    }

    #[test]
    fn restore_resumes_only_when_requested_was_playing_and_sleep_did_not_fire() {
        assert!(should_resume_after_story(
            true,
            &saved_snapshot(true, false)
        ));
        assert!(!should_resume_after_story(
            false,
            &saved_snapshot(true, false)
        ));
        assert!(!should_resume_after_story(
            true,
            &saved_snapshot(false, false)
        ));
        assert!(!should_resume_after_story(
            true,
            &saved_snapshot(true, true)
        ));
    }
}
