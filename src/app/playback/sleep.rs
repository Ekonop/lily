//! Sleep timer: pauses after some minutes, songs, or at the song's end.

use std::{
    rc::Rc,
    time::{Duration, Instant},
};

use slint::SharedString;

use crate::{app::App, i18n::tr, launch::MAX_SLEEP_MINUTES};

/// What the player bar sends for "End of song"; `-n` is `n` songs, 0 is off.
const END_OF_SONG: i32 = -1;
/// What the sleep menu's "Add 10 minutes" adds; the menu text says 10 too.
const EXTRA_MINUTES: u64 = 10;

fn paused() -> &'static str {
    tr!("Paused by the sleep timer")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum Sleep {
    At(Instant),
    EndOfSong,
    /// Songs left to finish, including the one playing (always >= 2).
    Songs(u32),
}

impl App {
    pub(in crate::app) fn set_sleep(self: &Rc<Self>, minutes: i32) {
        let minutes = minutes.min(MAX_SLEEP_MINUTES as i32);
        let sleep = sleep_from_code(minutes, Instant::now());
        let was_end = {
            let mut state = self.state.borrow_mut();
            let was_end = state.sleep == Some(Sleep::EndOfSong);
            state.sleep = sleep;
            was_end
        };
        if !matches!(sleep, Some(Sleep::At(_))) {
            self.sleep_timer.stop();
        }
        // The audio side fades over the last minute itself, so no timer ticks for it.
        self.player.set_sleep_fade(match sleep {
            Some(Sleep::At(at)) => Some(at),
            _ => None,
        });
        match sleep {
            // Let the song end rather than prefetching or running on past it.
            Some(Sleep::EndOfSong) => {
                self.unqueue_next();
                let current_id = self.state.borrow().queue.current().map(|t| t.id.clone());
                self.cancel_prefetches(current_id.as_deref());
                if self.is_casting() {
                    self.cast_sync();
                }
                self.prefetch_sung();
            }
            Some(Sleep::At(_)) => self.check_sleep(),
            Some(Sleep::Songs(_)) | None => {}
        }
        if was_end && sleep != Some(Sleep::EndOfSong) {
            self.prefetch_next();
        }
        self.show_sleep(if sleep.is_some() { minutes } else { 0 });
    }

    /// Pushes a running timed sleep back a few minutes, from its exact end.
    pub(in crate::app) fn extend_sleep(self: &Rc<Self>) {
        let at = {
            let mut state = self.state.borrow_mut();
            let Some(Sleep::At(at)) = state.sleep else {
                return;
            };
            let at = extended(at, Instant::now());
            state.sleep = Some(Sleep::At(at));
            at
        };
        // Moves the fade too, lifting it if it had started.
        self.player.set_sleep_fade(Some(at));
        // Restarts the timer for the new end.
        self.check_sleep();
    }

    // user transport or pick mid-fade means they're awake, so drop the timer and lift the fade
    pub(in crate::app) fn wake_from_sleep_fade(self: &Rc<Self>) {
        if self.is_playing_story_soundtrack() {
            return;
        }
        let sleep = self.state.borrow().sleep;
        if is_sleep_fading(sleep, Instant::now()) {
            self.set_sleep(0);
        }
    }

    /// Shows the minutes left and wakes again as they change, pausing once due.
    fn check_sleep(self: &Rc<Self>) {
        let Some(Sleep::At(at)) = self.state.borrow().sleep else {
            return;
        };
        let left = at.saturating_duration_since(Instant::now());
        if !left.is_zero() {
            self.show_sleep(minutes_left(left));
            self.after(&self.sleep_timer, until_next_minute(left), |app| {
                app.check_sleep()
            });
            return;
        }
        // A song stopped offline stays stopped.
        self.forget_carry_on();
        self.note_story_sleep_timer_fired();
        if !self.is_paused() && !self.stopped() {
            self.set_paused(true);
            if !self.is_playing_story_soundtrack() {
                self.toast(paused());
            }
        }
        // After the pause, as clearing the timer lifts its fade.
        self.set_sleep(0);
        self.sync_story_soundtrack_ui();
    }

    /// Counts a finished or skipped song against a song-count sleep timer.
    pub(in crate::app) fn sleep_song_finished(self: &Rc<Self>) {
        if self.is_playing_story_soundtrack() {
            return;
        }
        let next = {
            let mut state = self.state.borrow_mut();
            if !matches!(state.sleep, Some(Sleep::Songs(_))) {
                return;
            }
            state.sleep = count_down_song(state.sleep);
            state.sleep
        };
        match next {
            Some(Sleep::EndOfSong) => {
                // Stop gapless, prefetches, and Cast lookahead from carrying past the last song.
                self.unqueue_next();
                let current_id = self.state.borrow().queue.current().map(|t| t.id.clone());
                self.cancel_prefetches(current_id.as_deref());
                if self.is_casting() {
                    self.cast_sync();
                }
                self.prefetch_sung();
                self.show_sleep(END_OF_SONG);
            }
            Some(Sleep::Songs(n)) => self.show_sleep(-(n as i32)),
            Some(Sleep::At(_)) | None => {}
        }
    }

    /// Clears a song-count timer when playback stops at the end of the queue.
    pub(in crate::app) fn clear_song_sleep(self: &Rc<Self>) {
        if self.is_playing_story_soundtrack() {
            return;
        }
        if matches!(self.state.borrow().sleep, Some(Sleep::Songs(_))) {
            self.set_sleep(0);
        }
    }

    /// Whether it stopped at the song's end, showing the next song for Play.
    pub(in crate::app) fn sleep_at_end(self: &Rc<Self>) -> bool {
        if self.is_playing_story_soundtrack() || self.state.borrow().sleep != Some(Sleep::EndOfSong)
        {
            return false;
        }
        // stop first so clearing EndOfSong won't trigger prefetch_next; Cast stays connected
        self.teardown_playback(super::transport::CastStopMode::ParkIdle);
        self.set_sleep(0);
        let next = self.state.borrow_mut().queue.advance(false).cloned();
        let position = next.as_ref().map_or(0.0, |track| {
            let mut state = self.state.borrow_mut();
            state.playback.duration = track.seconds();
            state.resume_place();
            drop(state);
            self.resume_position()
        });
        self.cast_park_idle(position);
        if let Some(track) = next {
            self.apply_speed();
            self.present_as(&track, position, false);
            self.show_loading(false);
            // Unknown until it plays.
            let ui = self.ui();
            ui.set_np_quality(SharedString::new());
            ui.set_np_premium(false);
            self.report_playback_at(position);
        }
        self.toast(paused());
        true
    }

    /// Minutes left, `END_OF_SONG`, `-n` for `n` songs, or 0 for off.
    fn show_sleep(&self, minutes: i32) {
        self.ui().set_sleep_minutes(minutes);
    }
}

/// Parses the player bar's encoding into a timer state.
fn sleep_from_code(code: i32, now: Instant) -> Option<Sleep> {
    match code {
        END_OF_SONG => Some(Sleep::EndOfSong),
        ..=-2 => Some(Sleep::Songs(code.unsigned_abs())),
        1.. => Some(Sleep::At(now + Duration::from_mins(code as u64))),
        0 => None,
    }
}

/// A timed sleep moved `EXTRA_MINUTES` on, capped at the longest timer from now.
fn extended(at: Instant, now: Instant) -> Instant {
    (at + Duration::from_mins(EXTRA_MINUTES))
        .min(now + Duration::from_mins(MAX_SLEEP_MINUTES.into()))
}

fn is_sleep_fading(sleep: Option<Sleep>, now: Instant) -> bool {
    matches!(
        sleep,
        Some(Sleep::At(at)) if at.saturating_duration_since(now) < crate::audio::SLEEP_FADE
    )
}

/// Steps a song-count timer down; at 1 it falls through to `EndOfSong`.
fn count_down_song(sleep: Option<Sleep>) -> Option<Sleep> {
    match sleep {
        Some(Sleep::Songs(n)) if n > 2 => Some(Sleep::Songs(n - 1)),
        Some(Sleep::Songs(_)) => Some(Sleep::EndOfSong),
        other => other,
    }
}

/// Rounded up, so the last minute reads as 1 rather than off.
fn minutes_left(left: Duration) -> i32 {
    i32::try_from(left.as_secs().div_ceil(60).max(1)).unwrap_or(i32::MAX)
}

/// Until the minutes shown drop by one, or the timer is due.
fn until_next_minute(left: Duration) -> Duration {
    left - Duration::from_secs(left.as_secs().saturating_sub(1) / 60 * 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_minutes_up() {
        let secs = Duration::from_secs;
        assert_eq!(minutes_left(Duration::ZERO), 1);
        assert_eq!(minutes_left(secs(60)), 1);
        assert_eq!(minutes_left(secs(61)), 2);
        assert_eq!(minutes_left(secs(90 * 60)), 90);
    }

    #[test]
    fn wakes_as_the_minutes_shown_change() {
        let ms = Duration::from_millis;
        assert_eq!(until_next_minute(ms(500)), ms(500));
        assert_eq!(
            until_next_minute(ms(60_500)),
            ms(60_500),
            "the last minute runs out"
        );
        assert_eq!(until_next_minute(ms(61_500)), ms(1_500));
        let left = ms(90 * 60_000);
        assert_eq!(minutes_left(left - until_next_minute(left)), 89);
    }

    #[test]
    fn parses_sleep_codes() {
        let now = Instant::now();
        assert_eq!(sleep_from_code(0, now), None);
        assert_eq!(sleep_from_code(-1, now), Some(Sleep::EndOfSong));
        assert_eq!(sleep_from_code(-2, now), Some(Sleep::Songs(2)));
        assert_eq!(sleep_from_code(-10, now), Some(Sleep::Songs(10)));
        assert_eq!(
            sleep_from_code(15, now),
            Some(Sleep::At(now + Duration::from_mins(15)))
        );
    }

    #[test]
    fn counts_songs_down_into_end_of_song() {
        let s = Some(Sleep::Songs(3));
        let s = count_down_song(s);
        assert_eq!(s, Some(Sleep::Songs(2)));
        let s = count_down_song(s);
        assert_eq!(s, Some(Sleep::EndOfSong));
        // EndOfSong, timed and off stay untouched by song steps.
        assert_eq!(count_down_song(s), Some(Sleep::EndOfSong));
        let at = Some(Sleep::At(Instant::now()));
        assert_eq!(count_down_song(at), at);
        assert_eq!(count_down_song(None), None);
    }

    #[test]
    fn extends_a_clock_timer() {
        let now = Instant::now();
        let mins = Duration::from_mins;
        assert_eq!(extended(now + mins(5), now), now + mins(15));
        assert_eq!(
            extended(now + mins(715), now),
            now + mins(720),
            "capped at 12 hours from now"
        );
    }

    #[test]
    fn detects_sleep_fade_window() {
        let now = Instant::now();
        let secs = Duration::from_secs;
        assert!(!is_sleep_fading(Some(Sleep::At(now + secs(31))), now));
        assert!(!is_sleep_fading(Some(Sleep::At(now + secs(30))), now));
        assert!(is_sleep_fading(
            Some(Sleep::At(now + Duration::from_millis(29_900))),
            now
        ));
        assert!(is_sleep_fading(Some(Sleep::At(now)), now));
        assert!(is_sleep_fading(Some(Sleep::At(now)), now + secs(1)));
        assert!(!is_sleep_fading(Some(Sleep::EndOfSong), now));
        assert!(!is_sleep_fading(Some(Sleep::Songs(2)), now));
        assert!(!is_sleep_fading(None, now));
    }
}
