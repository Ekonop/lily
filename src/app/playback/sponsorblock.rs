//! SponsorBlock segment fetching, skipping, Undo, and slider bands.

use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    rc::Rc,
    time::Duration,
};

use slint::{Color, ComponentHandle, ModelRc, Timer, VecModel};
use tokio::task::AbortHandle;

use super::{
    super::{App, State, TICK},
    sleep::Sleep,
    take_matching_handle,
};
use crate::{
    Api as ApiGlobal, SeekBand,
    api::Track,
    i18n::tr,
    settings,
    sponsorblock::{self, SKIP_REACH_SECS, SegmentCategory, SegmentMemory, SkipSegment},
};

/// Debounce before persisting `segments.json` to disk.
const SAVE_AFTER: Duration = Duration::from_secs(10);
/// Coalesces rapid SponsorBlock category toggles into one fetch.
const TOGGLE_DEBOUNCE: Duration = Duration::from_millis(500);

/// Tolerance when matching segment start timestamps against `passed`.
const START_EPSILON: f64 = 0.05;
/// Floor for single-shot waits so clock jitter before a boundary never busy-spins.
const MIN_TIMER_WAIT: Duration = Duration::from_millis(10);

#[derive(Debug, Clone, PartialEq)]
pub(in crate::app) enum SkipAction {
    Jump {
        category: SegmentCategory,
        start: f64,
        target: f64,
    },
    EndOfTrack {
        category: SegmentCategory,
    },
}

#[derive(Default)]
pub(in crate::app) struct SponsorState {
    /// Track ID whose segments are loaded in `segments` / `active`.
    pub(in crate::app) for_id: Option<String>,
    /// Raw segments cached for `for_id`, unfiltered by enabled categories.
    segments: Vec<SkipSegment>,
    /// Active merged segments for `for_id` matching enabled categories and duration.
    active: Vec<SkipSegment>,
    /// Segment starts already skipped or explicitly sought into during this play.
    passed: Vec<f64>,
    /// Video IDs with an in-flight SponsorBlock fetch, aborted when skipped or stopped.
    asking: HashMap<String, AbortHandle>,
    /// Coalesces settings toggles so enabling several categories fetches one bucket.
    toggle_timer: Timer,
    /// Set whenever `State.segments` has entries not yet written to disk.
    pub(in crate::app) dirty: bool,
}

impl SponsorState {
    pub(in crate::app) fn reset(&mut self, id: Option<String>) {
        self.for_id = id;
        self.segments.clear();
        self.active.clear();
        self.passed.clear();
    }

    pub(in crate::app) fn clear_passed(&mut self) {
        self.passed.clear();
    }

    fn was_passed(&self, start: f64) -> bool {
        self.passed
            .iter()
            .any(|&seen| (seen - start).abs() < START_EPSILON)
    }

    pub(in crate::app) fn set_segments(
        &mut self,
        segments: Vec<SkipSegment>,
        wanted: &HashSet<SegmentCategory>,
        duration: f64,
    ) {
        self.segments = segments;
        self.recompute(wanted, duration);
    }

    pub(in crate::app) fn recompute(&mut self, wanted: &HashSet<SegmentCategory>, duration: f64) {
        self.active = sponsorblock::active_segments(&self.segments, wanted, duration);
    }

    /// Prunes `passed` past a manual seek and spares any segment landed directly inside.
    pub(in crate::app) fn sought(&mut self, position: f64) {
        self.passed.retain(|&start| start < position);
        for seg in &self.active {
            if position >= seg.start && position < seg.end && !self.was_passed(seg.start) {
                self.passed.push(seg.start);
            }
        }
    }

    /// Returns a skip if playback just entered an unpassed segment near its start.
    pub(in crate::app) fn next_skip(&mut self, position: f64, duration: f64) -> Option<SkipAction> {
        let seg = self.active.iter().find(|seg| {
            position >= seg.start
                && position < (seg.start + SKIP_REACH_SECS).min(seg.end)
                && !self.was_passed(seg.start)
        })?;
        let (category, start, end) = (seg.category, seg.start, seg.end);
        self.passed.push(start);
        if duration > 0.0 && end >= duration - 1.0 {
            Some(SkipAction::EndOfTrack { category })
        } else {
            Some(SkipAction::Jump {
                category,
                start,
                target: end,
            })
        }
    }

    /// Clock time until the next unpassed segment begins, if sooner than a tick.
    pub(in crate::app) fn wait_until_next(&self, position: f64, speed: f64) -> Option<Duration> {
        let next = self
            .active
            .iter()
            .find(|seg| seg.start > position && !self.was_passed(seg.start))?;
        let wait = (next.start - position) / speed.max(0.1);
        (wait > 0.0 && wait < TICK.as_secs_f64() * 1.5)
            .then(|| Duration::from_secs_f64(wait).max(MIN_TIMER_WAIT))
    }

    /// Aborts in-flight SponsorBlock fetches not belonging to `keep` (current, next, or downloads).
    pub(in crate::app) fn cancel_stale_asking(&mut self, keep: impl Fn(&str) -> bool) {
        self.asking.retain(|id, handle| {
            let retain = keep(id);
            if !retain {
                handle.abort();
            }
            retain
        });
    }

    pub(in crate::app) fn active(&self) -> &[SkipSegment] {
        &self.active
    }
}

/// Subtle band colour for each SponsorBlock category on the seek bar.
pub(in crate::app) fn band_colour(category: SegmentCategory) -> Color {
    match category {
        SegmentCategory::MusicOfftopic => Color::from_argb_u8(0xb8, 0xff, 0x99, 0x00),
        SegmentCategory::Sponsor => Color::from_argb_u8(0xb8, 0x00, 0xd4, 0x00),
        SegmentCategory::Selfpromo => Color::from_argb_u8(0xb8, 0xe6, 0xc2, 0x00),
        SegmentCategory::Interaction => Color::from_argb_u8(0xb8, 0xcc, 0x44, 0xff),
        SegmentCategory::Intro => Color::from_argb_u8(0xb8, 0x00, 0xd4, 0xe6),
        SegmentCategory::Outro => Color::from_argb_u8(0xb8, 0x4d, 0x79, 0xff),
    }
}

pub(in crate::app) fn skipped_message(category: SegmentCategory) -> &'static str {
    match category {
        SegmentCategory::MusicOfftopic => tr!("Skipped non-music part"),
        SegmentCategory::Sponsor => tr!("Skipped sponsor"),
        SegmentCategory::Selfpromo => tr!("Skipped self-promotion"),
        SegmentCategory::Interaction => tr!("Skipped interaction reminder"),
        SegmentCategory::Intro => tr!("Skipped intro"),
        SegmentCategory::Outro => tr!("Skipped outro"),
    }
}

fn seek_bands(active: &[SkipSegment], duration: f64) -> Vec<SeekBand> {
    if duration <= 0.0 {
        return Vec::new();
    }
    active
        .iter()
        .filter_map(|seg| {
            let start = (seg.start / duration).clamp(0.0, 1.0) as f32;
            let end = (seg.end / duration).clamp(0.0, 1.0) as f32;
            (end > start).then(|| SeekBand {
                start,
                end,
                colour: band_colour(seg.category),
            })
        })
        .collect()
}

impl App {
    /// Applies cached SponsorBlock segments for `track` immediately without hitting the network.
    pub(in crate::app) fn prepare_sponsorblock(&self, track: &Track, new_song: bool) {
        self.sponsor_timer.stop();
        self.sponsor_undo.set(None);
        let bands = {
            let mut state = self.state.borrow_mut();
            let wanted = SegmentCategory::applicable(track, &state.settings.sponsor_block);
            let duration = state.playback.duration;
            if new_song || state.sponsor.for_id.as_deref() != Some(track.id.as_str()) {
                state.sponsor.reset(Some(track.id.clone()));
            } else {
                state.sponsor.clear_passed();
            }
            if !wanted.is_empty()
                && let Some(entry) = state.segments.get(&track.id).cloned()
            {
                state
                    .sponsor
                    .set_segments(entry.segments, &wanted, duration);
            }
            seek_bands(state.sponsor.active(), duration)
        };
        self.set_skip_bands(bands);
    }

    /// Fetches SponsorBlock segments for the current track if missing or stale.
    pub(in crate::app) fn load_sponsorblock(self: &Rc<Self>) {
        let track = self.state.borrow().queue.current().cloned();
        if let Some(track) = track {
            self.fetch_sponsorblock(track);
        }
    }

    /// Prefetches SponsorBlock segments for an upcoming or downloaded track.
    pub(in crate::app) fn prefetch_sponsorblock(self: &Rc<Self>, track: Track) {
        if self.skips_prefetch() {
            return;
        }
        self.fetch_sponsorblock(track);
    }

    /// Cancels in-flight SponsorBlock fetches for skipped or stopped tracks, sparing downloads.
    pub(in crate::app) fn cancel_stale_sponsorblock(&self, keep_playback: bool) {
        let mut guard = self.state.borrow_mut();
        let state = &mut *guard;
        if state.sponsor.asking.is_empty() {
            return;
        }
        let current = keep_playback
            .then(|| state.queue.current().map(|t| t.id.clone()))
            .flatten();
        let next = (keep_playback && state.sleep != Some(Sleep::EndOfSong))
            .then(|| state.queue.peek_next().map(|t| t.id.clone()))
            .flatten();
        let downloading = state.downloading.as_ref().map(|(id, _)| id.clone());
        let queued = self.download_queued_ids.borrow();
        state.sponsor.cancel_stale_asking(|id| {
            current.as_deref() == Some(id)
                || next.as_deref() == Some(id)
                || downloading.as_deref() == Some(id)
                || queued.contains(id)
        });
    }

    fn fetch_sponsorblock(self: &Rc<Self>, track: Track) {
        let missing = {
            let state = self.state.borrow();
            let wanted = SegmentCategory::applicable(&track, &state.settings.sponsor_block);
            if wanted.is_empty() || state.sponsor.asking.contains_key(&track.id) {
                return;
            }
            let downloaded = state.downloads.contains(&track.id);
            let now = SegmentMemory::now_secs();
            let missing = state.segments.missing(&track.id, &wanted, downloaded, now);
            if missing.is_empty() {
                return;
            }
            missing
        };
        let id = track.id.clone();
        let insert_id = track.id.clone();
        let asked = missing.clone();
        let task_id = Rc::new(Cell::new(None));
        let my_id = Rc::clone(&task_id);
        let handle = self.spawn(
            async move { sponsorblock::fetch(&id, &asked).await },
            move |app, result| {
                let is_current = {
                    let mut state = app.state.borrow_mut();
                    if !take_matching_handle(&mut state.sponsor.asking, &track.id, my_id.get()) {
                        return;
                    }
                    match result {
                        Ok(_) if state.settings.sponsor_block.is_empty() => false,
                        Ok(segments) => {
                            let State {
                                segments: memory,
                                downloads,
                                sponsor,
                                queue,
                                settings,
                                playback,
                                ..
                            } = &mut *state;
                            let downloaded = downloads.contains(&track.id);
                            memory.merge(
                                track.id.clone(),
                                missing,
                                segments,
                                downloaded,
                                SegmentMemory::now_secs(),
                                |id| downloads.contains(id),
                            );
                            sponsor.dirty = true;
                            let current = queue.current().is_some_and(|t| t.id == track.id);
                            if current {
                                sponsor.for_id = Some(track.id.clone());
                                let applicable =
                                    SegmentCategory::applicable(&track, &settings.sponsor_block);
                                let merged = memory
                                    .get(&track.id)
                                    .map(|e| e.segments.clone())
                                    .unwrap_or_default();
                                sponsor.set_segments(merged, &applicable, playback.duration);
                            }
                            current
                        }
                        Err(e) => {
                            log::debug!("{}: SponsorBlock fetch failed: {e}", track.id);
                            false
                        }
                    }
                };
                if app.state.borrow().sponsor.dirty {
                    app.save_segments_soon();
                }
                if is_current {
                    app.refresh_sponsor_bands();
                    if app.state.borrow().playback.started && !app.player.is_paused() {
                        app.check_sponsorblock(app.position());
                    }
                    // Pick up any extra category enabled whilst this fetch was in flight.
                    app.load_sponsorblock();
                }
            },
        );
        task_id.set(Some(handle.id()));
        if let Some(old) = self
            .state
            .borrow_mut()
            .sponsor
            .asking
            .insert(insert_id, handle)
        {
            old.abort();
        }
    }

    /// Recomputes active bands for the current track, e.g. once duration or settings change.
    pub(in crate::app) fn refresh_sponsor_bands(&self) {
        let bands = {
            let mut state = self.state.borrow_mut();
            if let Some(track) = state.queue.current().cloned() {
                let wanted = SegmentCategory::applicable(&track, &state.settings.sponsor_block);
                let duration = state.playback.duration;
                if state.sponsor.for_id.as_deref() == Some(track.id.as_str()) {
                    state.sponsor.recompute(&wanted, duration);
                } else if let Some(entry) = state.segments.get(&track.id).cloned() {
                    state.sponsor.for_id = Some(track.id.clone());
                    state
                        .sponsor
                        .set_segments(entry.segments, &wanted, duration);
                }
                seek_bands(state.sponsor.active(), duration)
            } else {
                state.sponsor.reset(None);
                Vec::new()
            }
        };
        self.set_skip_bands(bands);
    }

    fn set_skip_bands(&self, bands: Vec<SeekBand>) {
        self.ui()
            .global::<ApiGlobal>()
            .set_skip_bands(ModelRc::new(VecModel::from(bands)));
    }

    /// Updates enabled SponsorBlock categories.
    pub(in crate::app) fn set_sponsor_block(self: &Rc<Self>, category: SegmentCategory, on: bool) {
        let was_empty = self.state.borrow().settings.sponsor_block.is_empty();
        self.update_settings(|s| {
            if on {
                s.sponsor_block.insert(category);
            } else {
                s.sponsor_block.remove(&category);
            }
        });
        let now_empty = self.state.borrow().settings.sponsor_block.is_empty();
        if was_empty && !now_empty {
            // Load existing cached segments before any fetch saves over segments.json.
            let loaded = SegmentMemory::load();
            let mut state = self.state.borrow_mut();
            state.segments = loaded;
            state.sponsor.dirty = false;
            state.sponsor.reset(None);
        } else if !was_empty && now_empty {
            self.segments_timer.stop();
            self.sponsor_timer.stop();
            let mut state = self.state.borrow_mut();
            state.sponsor.toggle_timer.stop();
            state.sponsor.cancel_stale_asking(|_| false);
            state.segments = SegmentMemory::default();
            state.sponsor.dirty = false;
            state.sponsor.reset(None);
        }
        self.refresh_sponsor_bands();
        if on {
            self.after(
                &self.state.borrow().sponsor.toggle_timer,
                TOGGLE_DEBOUNCE,
                |app| app.load_sponsorblock(),
            );
        }
    }

    /// Checks whether `position` enters a SponsorBlock segment and arms a precise timer for the next.
    pub(in crate::app) fn check_sponsorblock(self: &Rc<Self>, position: f64) {
        if self.looping() {
            return;
        }
        let (action, generation) = {
            let mut state = self.state.borrow_mut();
            let duration = state.playback.duration;
            let generation = state.playback.generation;
            let action = state.sponsor.next_skip(position, duration);
            (action, generation)
        };
        match action {
            Some(SkipAction::Jump {
                category,
                start,
                target,
            }) => {
                self.move_to(target);
                self.toast_with(skipped_message(category).to_owned(), tr!("Undo"));
                self.sponsor_undo.set(Some((generation, start)));
            }
            Some(SkipAction::EndOfTrack { category }) => {
                self.toast(skipped_message(category));
                self.state.borrow_mut().playback.failures = 0;
                self.mark_ended();
                if !self.sleep_at_end() {
                    self.next(false);
                }
            }
            None => self.arm_sponsor_timer(position),
        }
    }

    /// Arms a one-shot timer if the next unpassed segment starts before the next tick.
    pub(in crate::app) fn arm_sponsor_timer(self: &Rc<Self>, position: f64) {
        let wait = {
            let state = self.state.borrow();
            if !state.playback.started || self.player.is_paused() || self.player.is_buffering() {
                None
            } else {
                state
                    .sponsor
                    .wait_until_next(position, f64::from(state.speed()))
            }
        };
        if let Some(wait) = wait {
            self.after(&self.sponsor_timer, wait, |app| {
                if app.state.borrow().playback.started
                    && !app.player.is_paused()
                    && !app.player.is_buffering()
                {
                    app.check_sponsorblock(app.position());
                }
            });
        } else {
            self.sponsor_timer.stop();
        }
    }

    /// Undoes the last SponsorBlock skip, returning to `start` without re-skipping it this play.
    pub(in crate::app) fn undo_sponsor_skip(self: &Rc<Self>, generation: u64, start: f64) {
        if self.state.borrow().playback.generation != generation {
            return;
        }
        self.move_to(start);
    }

    fn save_segments_soon(self: &Rc<Self>) {
        self.after(&self.segments_timer, SAVE_AFTER, |app| {
            app.save_segments_in_background()
        });
    }

    fn take_unsaved_segments(&self) -> Option<SegmentMemory> {
        let mut state = self.state.borrow_mut();
        std::mem::take(&mut state.sponsor.dirty).then(|| state.segments.clone())
    }

    fn save_segments_in_background(self: &Rc<Self>) {
        let Some(copy) = self.take_unsaved_segments() else {
            return;
        };
        let ticket = settings::SEGMENTS_SAVES.ticket();
        let save = self.rt.spawn_blocking(move || copy.save(ticket));
        self.spawn(save, |app, saved| {
            if !matches!(saved, Ok(true)) {
                let mut state = app.state.borrow_mut();
                if !state.settings.sponsor_block.is_empty() {
                    state.sponsor.dirty = true;
                }
            }
        });
    }

    /// Flushes any unsaved SponsorBlock cache synchronously on exit.
    pub(in crate::app) fn save_segments_now(&self) {
        self.segments_timer.stop();
        let Some(copy) = self.take_unsaved_segments() else {
            return;
        };
        copy.save(settings::SEGMENTS_SAVES.ticket());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(category: SegmentCategory, start: f64, end: f64) -> SkipSegment {
        SkipSegment {
            category,
            start,
            end,
            length: None,
        }
    }

    #[test]
    fn skips_only_near_segment_start_and_respects_undo_and_manual_seek() {
        let mut state = SponsorState::default();
        let wanted = HashSet::from([SegmentCategory::Sponsor, SegmentCategory::Outro]);
        state.set_segments(
            vec![
                seg(SegmentCategory::Sponsor, 30.0, 60.0),
                seg(SegmentCategory::Outro, 180.0, 200.0),
            ],
            &wanted,
            200.0,
        );

        // Before start does nothing.
        assert_eq!(state.next_skip(29.5, 200.0), None);
        // Entering near start skips and records it passed.
        assert_eq!(
            state.next_skip(30.4, 200.0),
            Some(SkipAction::Jump {
                category: SegmentCategory::Sponsor,
                start: 30.0,
                target: 60.0,
            })
        );
        // Undoing back to 30.0 (without calling `sought`) does not re-skip.
        assert_eq!(state.next_skip(30.0, 200.0), None);
        assert_eq!(state.next_skip(30.5, 200.0), None);

        // Seeking manually back before 30.0 lets it skip again on playback.
        state.sought(15.0);
        assert_eq!(
            state.next_skip(30.1, 200.0),
            Some(SkipAction::Jump {
                category: SegmentCategory::Sponsor,
                start: 30.0,
                target: 60.0,
            })
        );

        // Seeking straight into the start of a segment spares it instead of bouncing out.
        state.sought(15.0);
        state.sought(30.3);
        assert_eq!(state.next_skip(30.4, 200.0), None);

        // Mid-segment position past SKIP_REACH_SECS never triggers a skip.
        state.clear_passed();
        assert_eq!(state.next_skip(30.0 + SKIP_REACH_SECS + 0.5, 200.0), None);

        // Outro running to the end of the track advances instead of jumping with Undo.
        assert_eq!(
            state.next_skip(180.2, 200.0),
            Some(SkipAction::EndOfTrack {
                category: SegmentCategory::Outro,
            })
        );
    }

    #[test]
    fn builds_clamped_seek_bands_for_active_segments() {
        let bands = seek_bands(
            &[
                seg(SegmentCategory::MusicOfftopic, 0.0, 20.0),
                seg(SegmentCategory::Sponsor, 100.0, 150.0),
            ],
            200.0,
        );
        assert_eq!(bands.len(), 2);
        assert!((bands[0].start - 0.0).abs() < 1e-6);
        assert!((bands[0].end - 0.1).abs() < 1e-6);
        assert!((bands[1].start - 0.5).abs() < 1e-6);
        assert!((bands[1].end - 0.75).abs() < 1e-6);
        assert!(seek_bands(&[], 0.0).is_empty());
    }

    #[test]
    fn arms_timer_only_when_next_unpassed_segment_is_imminent() {
        let mut state = SponsorState::default();
        let wanted = HashSet::from([SegmentCategory::Sponsor]);
        state.set_segments(
            vec![seg(SegmentCategory::Sponsor, 30.0, 45.0)],
            &wanted,
            120.0,
        );
        assert_eq!(state.wait_until_next(25.0, 1.0), None);
        let wait = state.wait_until_next(29.8, 1.0).unwrap();
        assert!((wait.as_secs_f64() - 0.2).abs() < 0.01);
        // Playback at 2x speed halves clock wait time.
        let fast = state.wait_until_next(29.6, 2.0).unwrap();
        assert!((fast.as_secs_f64() - 0.2).abs() < 0.01);
        // Sub-10 ms waits clamp up to the floor to avoid busy-spinning.
        assert_eq!(state.wait_until_next(29.9999, 1.0), Some(MIN_TIMER_WAIT));
        // Once skipped/passed, no timer is armed for it.
        let _ = state.next_skip(30.1, 120.0);
        assert_eq!(state.wait_until_next(29.8, 1.0), None);
    }

    #[test]
    fn cancels_stale_in_flight_sponsorblock_fetches_while_sparing_wanted() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let keep_task = rt.spawn(std::future::pending::<()>());
        let stale_task = rt.spawn(std::future::pending::<()>());
        let mut state = SponsorState::default();
        state.asking.insert("keep".into(), keep_task.abort_handle());
        state
            .asking
            .insert("stale".into(), stale_task.abort_handle());

        state.cancel_stale_asking(|id| id == "keep");

        assert!(state.asking.contains_key("keep"));
        assert!(!state.asking.contains_key("stale"));
        assert!(rt.block_on(stale_task).unwrap_err().is_cancelled());
        keep_task.abort();
    }
}
