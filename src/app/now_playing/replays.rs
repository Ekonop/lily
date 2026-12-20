//! The playing track's most replayed curve and podcast chapters, fetched together
//! via `Api::markers_for`.

use std::{fmt::Write, rc::Rc, time::Duration};

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use tokio::task::AbortHandle;

use super::super::{App, s, window};
use crate::{
    Api as ApiGlobal, ChapterItem,
    api::{self, Chapter, Markers, Replays, Track, chapter_at},
    i18n::{self, tr},
    lru::LruCache,
};

/// Tracks whose answers stay in RAM, evicting the least recently used past this cap.
const KEPT: usize = 64;
/// Settle delay for non-episode tracks so rapid skipping never asks YouTube for heatmaps.
const REPLAYS_SETTLE: Duration = Duration::from_millis(1500);

/// The path commands and best part shown.
type Shown = (SharedString, f32);

pub(in crate::app) struct ReplayCurves {
    /// The track whose markers show, wait on the settle timer, or are in flight.
    shown: Option<String>,
    /// Each track's markers; failures are never kept.
    kept: LruCache<String, Markers>,
    /// Active marker lookup, aborted on track change, stop or retry.
    in_flight: Option<AbortHandle>,
    /// Bumped on every fetch start or abort so late callbacks drop cleanly.
    fetch_gen: u64,
    /// Chapters of the currently presented track.
    chapters: Vec<Chapter>,
    /// Currently highlighted chapter index so unchanged ticks skip UI writes.
    active_chapter: Option<usize>,
}

impl Default for ReplayCurves {
    fn default() -> Self {
        Self {
            shown: None,
            kept: LruCache::new(KEPT),
            in_flight: None,
            fetch_gen: 0,
            chapters: Vec::new(),
            active_chapter: None,
        }
    }
}

impl ReplayCurves {
    pub(in crate::app) fn has_cached(&self, id: &str) -> bool {
        self.kept.peek(id).is_some()
    }

    pub(in crate::app) fn chapter_start(&self, index: usize) -> Option<f64> {
        self.chapters.get(index).map(|c| c.start)
    }

    fn abort_in_flight(&mut self) {
        self.fetch_gen = self.fetch_gen.wrapping_add(1);
        if let Some(handle) = self.in_flight.take() {
            handle.abort();
        }
    }
}

/// Local files and private uploads never have YouTube replay heatmaps or chapters.
fn skips_markers(track: &Track) -> bool {
    track.is_local() || track.upload
}

/// The heat as an area in a 100 by 1 box, each point mid its stretch.
fn curve(heat: &[f32]) -> SharedString {
    let mut path = String::with_capacity(16 * (heat.len() + 2));
    path.push_str("M0 1");
    let step = 100.0 / heat.len() as f32;
    for (point, value) in heat.iter().enumerate() {
        let _ = write!(
            path,
            " L{:.2} {:.3}",
            step * (point as f32 + 0.5),
            1.0 - value
        );
    }
    path.push_str(" L100 1 Z");
    path.into()
}

fn shown(replays: Option<&Replays>) -> Option<Shown> {
    replays.map(|r| (curve(&r.heat), r.best.unwrap_or(-1.0)))
}

fn chapter_marks(chapters: &[Chapter], duration: f64) -> Vec<f32> {
    if duration <= 0.0 || chapters.is_empty() {
        return Vec::new();
    }
    chapters
        .iter()
        .filter_map(|c| {
            let frac = c.start / duration;
            (frac > 0.0 && frac < 1.0).then_some(frac as f32)
        })
        .collect()
}

fn chapter_items(chapters: &[Chapter]) -> Vec<ChapterItem> {
    chapters
        .iter()
        .map(|c| ChapterItem {
            title: s(&c.title),
            time: s(api::format_duration(c.start.max(0.0).round() as u32)),
            start: c.start as f32,
        })
        .collect()
}

impl App {
    /// Asks for the playing track's replays curve and chapters while on screen,
    /// settling non-episodes by 1.5 s so rapid skipping stays quiet.
    pub(in crate::app) fn load_replays(self: &Rc<Self>) {
        self.load_replays_inner(false);
    }

    fn load_replays_inner(self: &Rc<Self>, force: bool) {
        let ui = self.ui();
        let (track, generation) = {
            let state = self.state.borrow();
            (state.queue.current().cloned(), state.playback.generation)
        };
        let Some(track) = track.filter(|t| !skips_markers(t)) else {
            self.replays_timer.stop();
            self.state.borrow_mut().replay_curves.abort_in_flight();
            self.set_chapters_state(false, SharedString::new());
            return;
        };
        if !window::is_shown(&ui) {
            return;
        }
        let id = track.id.clone();
        let kept = {
            let curves = &mut self.state.borrow_mut().replay_curves;
            if !force && curves.shown.as_ref() == Some(&id) {
                return;
            }
            if let Some(kept) = curves.kept.get(&id).cloned() {
                curves.shown = Some(id.clone());
                curves.abort_in_flight();
                Some(kept)
            } else {
                None
            }
        };
        if let Some(kept) = kept {
            self.replays_timer.stop();
            self.show_markers(kept);
            return;
        }
        let include_chapters = track.video || track.is_episode();
        if force || track.is_episode() {
            if !force && crate::platform::network::offline() {
                return;
            }
            self.replays_timer.stop();
            {
                let curves = &mut self.state.borrow_mut().replay_curves;
                curves.abort_in_flight();
                curves.shown = Some(id.clone());
            }
            self.fetch_markers(id, include_chapters);
            return;
        }
        // Non-episode tracks wait for playback to start, unpaused, and off metered/Battery Saver.
        if !self.is_playing_active() || self.skips_prefetch() {
            return;
        }
        self.replays_timer.stop();
        {
            let curves = &mut self.state.borrow_mut().replay_curves;
            curves.abort_in_flight();
            curves.shown = Some(id.clone());
        }
        self.after(&self.replays_timer, REPLAYS_SETTLE, move |app| {
            let active = app.is_playing_active();
            let ready = {
                let mut state = app.state.borrow_mut();
                let still = state.playback.generation == generation
                    && active
                    && state.replay_curves.shown.as_deref() == Some(id.as_str())
                    && !app.skips_prefetch()
                    && window::is_shown(&app.ui());
                if !still && state.replay_curves.shown.as_deref() == Some(id.as_str()) {
                    state.replay_curves.shown = None;
                }
                still
            };
            if ready {
                app.fetch_markers(id.clone(), include_chapters);
            }
        });
    }

    fn fetch_markers(self: &Rc<Self>, id: String, include_chapters: bool) {
        let fetch_gen = {
            let curves = &mut self.state.borrow_mut().replay_curves;
            curves.abort_in_flight();
            curves.fetch_gen
        };
        self.set_chapters_state(include_chapters, SharedString::new());
        let api = self.api.clone();
        let asked = id.clone();
        let kept_id = id.clone();
        let handle = self.spawn(
            async move { api.markers_for(&asked, include_chapters).await },
            move |app, result| {
                let outcome = {
                    let curves = &mut app.state.borrow_mut().replay_curves;
                    let current =
                        curves.fetch_gen == fetch_gen && curves.shown.as_ref() == Some(&kept_id);
                    if current {
                        curves.in_flight = None;
                    }
                    match result {
                        // Kept even once the track has changed, for when it plays again.
                        Ok(markers) => {
                            curves.kept.set(kept_id, markers.clone());
                            current.then_some(Ok(markers))
                        }
                        Err(e) => {
                            log::debug!("could not load the track's markers: {e}");
                            // Asked again when next shown or retried.
                            if current {
                                curves.shown = None;
                            }
                            current.then_some(Err(e))
                        }
                    }
                };
                match outcome {
                    Some(Ok(markers)) => app.show_markers(markers),
                    Some(Err(e)) => {
                        let message = s(tr!("Couldn't load chapters: {}", i18n::text(&e)));
                        app.set_chapters_state(false, message);
                    }
                    None => {}
                }
            },
        );
        let curves = &mut self.state.borrow_mut().replay_curves;
        if curves.fetch_gen == fetch_gen && curves.shown.as_ref() == Some(&id) {
            curves.in_flight = Some(handle);
        } else {
            handle.abort();
        }
    }

    /// Retries loading markers and chapters for the current track after a failure.
    pub(in crate::app) fn retry_chapters(self: &Rc<Self>) {
        self.replays_timer.stop();
        {
            let mut state = self.state.borrow_mut();
            state.replay_curves.abort_in_flight();
            if let Some(id) = state.queue.current().map(|t| t.id.clone()) {
                state.replay_curves.shown = None;
                state.replay_curves.kept.remove(&id);
            }
        }
        self.load_replays_inner(true);
    }

    fn set_chapters_state(&self, loading: bool, error: SharedString) {
        let ui = self.ui();
        let api = ui.global::<ApiGlobal>();
        api.set_chapters_loading(loading);
        api.set_chapters_error(error);
    }

    /// Cancels non-episode replay heatmap timers and in-flight fetches when Battery Saver turns on.
    pub(in crate::app) fn cancel_non_episode_replays(&self) {
        let is_episode = self
            .state
            .borrow()
            .queue
            .current()
            .is_some_and(Track::is_episode);
        if is_episode {
            return;
        }
        let had_timer = self.replays_timer.running();
        self.replays_timer.stop();
        let cancelled = {
            let curves = &mut self.state.borrow_mut().replay_curves;
            let had_flight = curves.in_flight.is_some();
            curves.abort_in_flight();
            if (had_timer || had_flight)
                && curves
                    .shown
                    .as_deref()
                    .is_some_and(|id| !curves.has_cached(id))
            {
                curves.shown = None;
            }
            had_flight
        };
        if cancelled {
            self.set_chapters_state(false, SharedString::new());
        }
    }

    /// Blanks the curve and chapters, aborting any timer or lookup for the old track.
    pub(in crate::app) fn forget_replays(&self) {
        self.replays_timer.stop();
        {
            let curves = &mut self.state.borrow_mut().replay_curves;
            curves.abort_in_flight();
            curves.shown = None;
            curves.chapters.clear();
            curves.active_chapter = None;
        }
        self.show_markers(Markers::default());
    }

    fn show_markers(&self, entry: Markers) {
        let (curve, best) =
            shown(entry.replays.as_ref()).unwrap_or_else(|| (SharedString::new(), -1.0));
        let items = chapter_items(&entry.chapters);
        let duration = {
            let mut state = self.state.borrow_mut();
            state.replay_curves.chapters = entry.chapters;
            state.replay_curves.active_chapter = None;
            state.playback.duration
        };
        let marks = chapter_marks(&self.state.borrow().replay_curves.chapters, duration);
        let ui = self.ui();
        let api = ui.global::<ApiGlobal>();
        api.set_replay_curve(curve);
        api.set_best_part(best);
        api.set_chapter_marks(ModelRc::new(VecModel::from(marks)));
        api.set_chapters_loading(false);
        api.set_chapters_error(SharedString::new());
        self.chapters_model.set_vec(items);
        ui.set_np_chapter(SharedString::new());
        ui.set_chapter_current(-1);
        let position = self.position();
        self.update_active_chapter(position);
    }

    /// Recomputes chapter marks once `playback.duration` becomes known from the stream.
    pub(in crate::app) fn refresh_chapter_marks(&self) {
        let marks = {
            let state = self.state.borrow();
            chapter_marks(&state.replay_curves.chapters, state.playback.duration)
        };
        self.ui()
            .global::<ApiGlobal>()
            .set_chapter_marks(ModelRc::new(VecModel::from(marks)));
    }

    /// Updates the active chapter title and index when playback crosses a chapter boundary.
    pub(in crate::app) fn update_active_chapter(&self, position: f64) {
        let changed = {
            let curves = &mut self.state.borrow_mut().replay_curves;
            let next = chapter_at(&curves.chapters, position);
            if next == curves.active_chapter {
                None
            } else {
                curves.active_chapter = next;
                let title = next
                    .and_then(|i| curves.chapters.get(i))
                    .map(|c| s(&c.title))
                    .unwrap_or_default();
                Some((next, title))
            }
        };
        if let Some((index, title)) = changed {
            let ui = self.ui();
            ui.set_np_chapter(title);
            ui.set_chapter_current(index.map_or(-1, |i| i as i32));
        }
    }

    /// Seeks straight to the start of chapter `index`.
    pub(in crate::app) fn seek_to_chapter(self: &Rc<Self>, index: usize) {
        let start = self.state.borrow().replay_curves.chapter_start(index);
        if let Some(start) = start {
            self.seek_to(start);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draws_the_heat_as_an_area_rising_from_the_track() {
        assert_eq!(
            curve(&[0.0, 1.0]).as_str(),
            "M0 1 L25.00 1.000 L75.00 0.000 L100 1 Z"
        );
        let found = shown(Some(&Replays {
            heat: vec![0.5],
            best: None,
        }));
        assert_eq!(found.map(|(_, best)| best), Some(-1.0), "no best part");
    }

    // Asserts Windows' own behaviour (collation, Win32 error codes, file
    // sharing, drive letters or the bundled Win32 sort keys); off Windows the
    // behaviour under it does not exist to assert.
    #[cfg(windows)]
    #[test]
    fn skips_local_files_and_uploads_and_evicts_lru_past_64() {
        let local = Track {
            id: "C:\\Music\\song.flac".into(),
            ..Default::default()
        };
        let upload = Track {
            id: "dQw4w9WgXcQ".into(),
            upload: true,
            ..Default::default()
        };
        let normal = Track {
            id: "dQw4w9WgXcQ".into(),
            ..Default::default()
        };
        assert!(skips_markers(&local));
        assert!(skips_markers(&upload));
        assert!(!skips_markers(&normal));

        let mut curves = ReplayCurves::default();
        for i in 0..KEPT {
            curves.kept.set(format!("t{i}"), Markers::default());
        }
        assert!(curves.kept.get("t0").is_some());
        curves.kept.set("t-new".into(), Markers::default());
        assert!(curves.has_cached("t0"));
        assert!(!curves.has_cached("t1"), "oldest untouched entry evicted");
        assert!(curves.has_cached("t-new"));
        assert_eq!(curves.kept.len(), KEPT);
    }

    #[test]
    fn builds_chapter_marks_and_selects_active_chapter() {
        let chapters = vec![
            Chapter {
                title: "Intro".into(),
                start: 0.0,
            },
            Chapter {
                title: "Topic A".into(),
                start: 60.0,
            },
            Chapter {
                title: "Topic B".into(),
                start: 180.0,
            },
        ];
        // 0.0 sits at the start edge so only interior boundaries become gap marks.
        let marks = chapter_marks(&chapters, 240.0);
        assert_eq!(marks, vec![0.25, 0.75]);
        assert!(chapter_marks(&chapters, 0.0).is_empty());
        assert_eq!(chapter_at(&chapters, 0.0), Some(0));
        assert_eq!(chapter_at(&chapters, 59.9), Some(0));
        assert_eq!(chapter_at(&chapters, 60.0), Some(1));
        assert_eq!(chapter_at(&chapters, 200.0), Some(2));
        let items = chapter_items(&chapters);
        assert_eq!(items[0].time.as_str(), "0:00");
        assert_eq!(items[1].time.as_str(), "1:00");
        assert_eq!(items[2].time.as_str(), "3:00");
    }
}
