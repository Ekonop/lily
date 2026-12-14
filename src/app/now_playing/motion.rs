//! The full player's animated artwork: found and downloaded on Tokio, then
//! decoded on a thread of its own and drawn frame by frame from a timer, as
//! Apple Music does, freezing while the song is paused.

use std::{
    path::PathBuf,
    rc::Rc,
    sync::mpsc::TryRecvError,
    time::{Duration, Instant},
};

use slint::{ComponentHandle, Image, Rgba8Pixel, SharedPixelBuffer};

use super::super::App;
use crate::{Api as ApiGlobal, LyricShare, ReplayStory, motion::video, settings};

/// While waiting on the decoder for a frame.
const FRAME_TICK: Duration = Duration::from_millis(8);
/// Brief pause grace before tearing down the decoder so quick unpauses stay instant.
const PAUSE_GRACE: Duration = Duration::from_secs(2);
/// A tick held up longer than this, as by a stall, doesn't skip the clip on.
const MAX_STEP: Duration = Duration::from_millis(100);
/// How often a clip on a cloaked window, as on another desktop, checks it's back.
const CLOAKED_POLL: Duration = Duration::from_secs(1);
/// Settle delay before fetching animated artwork over the network.
const MOTION_SETTLE: Duration = Duration::from_millis(1500);

/// A clip being drawn.
pub(in crate::app) struct Playing {
    clip: PathBuf,
    /// None while hidden or paused past grace so nothing stays decoding.
    frames: Option<video::Stream>,
    next: Option<video::Frame>,
    // Current and previous displayed frames, recycled once Slint moves on.
    held: [Option<SharedPixelBuffer<Rgba8Pixel>>; 2],
    /// Time the clip has played, which stops while the song is paused.
    played: Duration,
    last_tick: Instant,
    /// When cloaking was last asked and the answer, asked at most once per `CLOAKED_POLL`.
    cloaked: Option<(Instant, bool)>,
    shown: bool,
    pause_grace: bool,
}

impl Playing {
    fn drop_decoder(&mut self) {
        self.frames = None;
        self.next = None;
        self.held = [None, None];
        self.played = Duration::ZERO;
        self.pause_grace = false;
    }
}

impl App {
    /// True while a clip is playing, waiting on its settle timer, or fetching.
    pub(in crate::app) fn motion_busy(self: &Rc<Self>) -> bool {
        if self.motion_playing.borrow().is_some() {
            // Wake a poster-frozen or pause-parked clip when playback resumes.
            self.resume_motion();
            return true;
        }
        if self.motion_delay_timer.running() {
            return true;
        }
        self.has_motion_fetch()
    }

    fn has_motion_fetch(&self) -> bool {
        match self.motion_fetch.take() {
            Some(handle) => {
                self.motion_fetch.set(Some(handle));
                true
            }
            None => false,
        }
    }

    /// Stops any clip, plays a disk-cached one straight away, or arms a 1.5 s settle
    /// timer for a network lookup while visibly playing off metered/Battery Saver.
    pub(in crate::app) fn refresh_motion(self: &Rc<Self>) {
        self.refresh_motion_inner(None);
    }

    /// Like `refresh_motion`, reusing an already-probed disk clip (`Some(None)` = known miss).
    pub(super) fn refresh_motion_with(self: &Rc<Self>, probed: Option<PathBuf>) {
        self.refresh_motion_inner(Some(probed));
    }

    /// True when the full player isn't actually visible to the user (minimised, covered by an
    /// overlay, cloaked onto another virtual desktop, or occluded behind another window).
    fn motion_view_hidden(&self, ui: &crate::AppWindow) -> bool {
        if !super::super::window::is_shown(ui) {
            return true;
        }
        let covered = ui.get_settings_open()
            || ui.global::<LyricShare>().get_open()
            || ui.global::<ReplayStory>().get_open();
        covered
            || super::super::window::is_cloaked(ui)
            || (!self.in_front() && crate::app::window::is_occluded(ui))
    }

    fn schedule_motion_fetch(
        self: &Rc<Self>,
        track: crate::api::Track,
        generation: u64,
        delay: Duration,
        waited_visible: bool,
    ) {
        self.after(&self.motion_delay_timer, delay, move |app| {
            if app.motion_generation.get() != generation {
                return;
            }
            let ui = app.ui();
            let still_playing =
                ui.global::<ApiGlobal>().get_is_playing() && !app.is_paused() && !app.stopped();
            if !still_playing
                || app.skips_prefetch()
                || !ui.get_full_player()
                || !super::super::window::is_shown(&ui)
            {
                return;
            }
            // No download while hidden; once visible again, settle afresh before fetching.
            if app.motion_view_hidden(&ui) {
                app.schedule_motion_fetch(track.clone(), generation, CLOAKED_POLL, false);
                return;
            }
            if !waited_visible {
                app.schedule_motion_fetch(track.clone(), generation, MOTION_SETTLE, true);
                return;
            }
            let motion = app.motion.clone();
            let track = track.clone();
            let handle = app.spawn(
                async move { motion.clip(&track).await },
                move |app, found| {
                    if app.motion_generation.get() != generation {
                        return;
                    }
                    app.motion_fetch.set(None);
                    // Spotify may have taken its sign-in back.
                    app.ui()
                        .set_spotify_signed_in(app.motion.spotify_signed_in());
                    match found {
                        Ok(Some(clip)) => app.start_motion(clip),
                        Ok(None) => {}
                        Err(e) => log::warn!("{e}"),
                    }
                },
            );
            if app.motion_generation.get() == generation {
                if let Some(old) = app.motion_fetch.replace(Some(handle)) {
                    old.abort();
                }
            } else {
                handle.abort();
            }
        });
    }

    fn refresh_motion_inner(self: &Rc<Self>, probed: Option<Option<PathBuf>>) {
        self.stop_motion();
        let ui = self.ui();
        if !ui.get_full_player() {
            return;
        }
        let (animated_art, track) = {
            let state = self.state.borrow();
            (state.settings.animated_art, state.queue.current().cloned())
        };
        if self.saving_power.get() || !animated_art {
            // Static cover may have been skipped while cached motion was expected to cover it.
            if ui.get_np_cover().size().width == 0 {
                self.load_static_cover_fallback();
            }
            return;
        }
        let Some(track) = track.filter(|t| !t.is_local() && !t.upload && !t.is_episode()) else {
            return;
        };
        // Disk-cached clips start at 0 ms even on a paused or restored track.
        let cached = match probed {
            Some(clip) => clip,
            None => self.motion.cached_clip(&track),
        };
        if let Some(clip) = cached {
            self.start_motion(clip);
            return;
        }
        let playing =
            ui.global::<ApiGlobal>().get_is_playing() && !self.is_paused() && !self.stopped();
        if !playing || self.skips_prefetch() || !super::super::window::is_shown(&ui) {
            return;
        }
        self.schedule_motion_fetch(track, self.motion_generation.get(), MOTION_SETTLE, true);
    }

    pub(in crate::app) fn stop_motion(&self) {
        self.motion_generation.set(self.motion_generation.get() + 1);
        self.motion_timer.stop();
        self.motion_delay_timer.stop();
        if let Some(handle) = self.motion_fetch.take() {
            handle.abort();
        }
        // Dropping the receiver ends the decoding thread.
        if self.motion_playing.borrow_mut().take().is_some() {
            self.ui().set_np_motion(Image::default());
        }
    }

    /// Stops timers, cancels any pending fetch, and drops decoding while hidden.
    pub(in crate::app) fn pause_motion_hidden(&self) {
        self.motion_generation.set(self.motion_generation.get() + 1);
        self.motion_timer.stop();
        self.motion_delay_timer.stop();
        if let Some(handle) = self.motion_fetch.take() {
            handle.abort();
        }
        if let Some(clip) = self.motion_playing.borrow_mut().as_mut() {
            clip.drop_decoder();
        }
    }

    // Restarts decoding or refetches motion art once the full player is visible again.
    pub(in crate::app) fn resume_motion(self: &Rc<Self>) {
        let ui = self.ui();
        if !ui.get_full_player() || !super::super::window::is_shown(&ui) || self.saving_power.get()
        {
            return;
        }
        let playing = ui.global::<ApiGlobal>().get_is_playing();
        let has_clip = {
            let mut slot = self.motion_playing.borrow_mut();
            if let Some(clip) = slot.as_mut() {
                if !playing && clip.shown {
                    return;
                }
                if !clip.pause_grace && clip.frames.is_some() && self.motion_timer.running() {
                    return;
                }
                clip.pause_grace = false;
                clip.last_tick = Instant::now();
                true
            } else {
                false
            }
        };
        if has_clip {
            self.motion_tick();
        } else if playing
            && !self.is_paused()
            && !self.stopped()
            && !self.motion_delay_timer.running()
            && !self.has_motion_fetch()
        {
            self.refresh_motion();
        }
    }

    fn start_motion(self: &Rc<Self>, clip: PathBuf) {
        // Refresh the clip's mtime off-thread so cache pruning keeps recent art.
        let touch_path = clip.clone();
        self.rt.spawn_blocking(move || {
            settings::touch(&touch_path);
        });
        *self.motion_playing.borrow_mut() = Some(Playing {
            clip,
            frames: None,
            next: None,
            held: [None, None],
            played: Duration::ZERO,
            last_tick: Instant::now(),
            cloaked: None,
            shown: false,
            pause_grace: false,
        });
        self.motion_tick();
    }

    /// Draws the frame due, if any, then sets the timer for the next one.
    fn motion_tick(self: &Rc<Self>) {
        let Some(wait) = self.motion_frame() else {
            return;
        };
        self.after(&self.motion_timer, wait, |app| app.motion_tick());
    }

    /// Draws the frame due and says how long until the next, or None once
    /// the clip has stopped. Decodes only while the window is shown.
    fn motion_frame(self: &Rc<Self>) -> Option<Duration> {
        let ui = self.ui();
        let shown = super::super::window::is_shown(&ui);
        let playing = ui.global::<ApiGlobal>().get_is_playing();
        let mut slot = self.motion_playing.borrow_mut();
        let clip = slot.as_mut()?;
        let now = Instant::now();
        let step = now.duration_since(clip.last_tick).min(MAX_STEP);
        clip.last_tick = now;
        if !shown {
            // Drop decoding right away and let resume_motion kick it back off on restore.
            clip.drop_decoder();
            return None;
        }
        // Uncloaking or uncovering sends no event, so poll slowly instead of decoding unseen.
        if clip.shown {
            let covered = ui.get_settings_open()
                || ui.global::<LyricShare>().get_open()
                || ui.global::<ReplayStory>().get_open();
            if covered {
                clip.drop_decoder();
                return playing.then_some(CLOAKED_POLL);
            }
            let hidden = match clip.cloaked {
                Some((at, hidden)) if now.duration_since(at) < CLOAKED_POLL => hidden,
                _ => {
                    let hidden = super::super::window::is_cloaked(&ui)
                        || (!self.in_front() && crate::app::window::is_occluded(&ui));
                    clip.cloaked = Some((now, hidden));
                    hidden
                }
            };
            if hidden {
                clip.drop_decoder();
                return playing.then_some(CLOAKED_POLL);
            }
        }
        // The first frame is drawn even while paused, then held.
        let first = !clip.shown;
        if !playing && !first {
            if clip.frames.is_none() || clip.pause_grace {
                clip.drop_decoder();
                return None;
            }
            clip.pause_grace = true;
            return Some(PAUSE_GRACE);
        }
        clip.pause_grace = false;
        if !first {
            clip.played += step;
        }
        let stream = clip
            .frames
            .get_or_insert_with(|| video::play(clip.clip.clone()));
        // Late frames are skipped, keeping the latest due.
        let mut due: Option<video::Frame> = None;
        loop {
            if clip.next.is_none() {
                match stream.frames.try_recv() {
                    Ok(frame) => clip.next = Some(frame),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        // It won't decode here, so fall back to the full-player still cover.
                        drop(slot);
                        self.stop_motion();
                        if ui.get_full_player() && ui.get_np_cover().size().width == 0 {
                            self.load_static_cover_fallback();
                        }
                        return None;
                    }
                }
            }
            let Some(frame) = clip.next.take_if(|f| first || f.at <= clip.played) else {
                break;
            };
            if let Some(skipped) = due.replace(frame) {
                stream.recycle(skipped.pixels);
            }
            if first {
                break;
            }
        }
        if let Some(frame) = due {
            if first {
                clip.played = frame.at;
            }
            clip.shown = true;
            let pixels = frame.pixels;
            ui.set_np_motion(Image::from_rgba8_premultiplied(pixels.clone()));
            let prev = clip.held[0].replace(pixels);
            if let Some(done) = std::mem::replace(&mut clip.held[1], prev) {
                stream.recycle(done);
            }
            if first && !playing {
                clip.drop_decoder();
                return None;
            }
        }
        Some(match &clip.next {
            Some(next) => next.at.saturating_sub(clip.played).min(MAX_STEP),
            None => FRAME_TICK,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drop_decoder_resets_runtime_decoding_state() {
        let mut playing = Playing {
            clip: PathBuf::from("clip.mp4"),
            frames: None,
            next: None,
            held: [
                Some(SharedPixelBuffer::new(1, 1)),
                Some(SharedPixelBuffer::new(1, 1)),
            ],
            played: Duration::from_secs(3),
            last_tick: Instant::now(),
            cloaked: Some((Instant::now(), false)),
            shown: true,
            pause_grace: true,
        };
        playing.drop_decoder();
        assert!(playing.frames.is_none());
        assert!(playing.next.is_none());
        assert!(playing.held[0].is_none());
        assert!(playing.held[1].is_none());
        assert_eq!(playing.played, Duration::ZERO);
        assert!(!playing.pause_grace);
        assert!(playing.shown);
    }
}
