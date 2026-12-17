use std::{cell::Cell, path::PathBuf, rc::Rc, time::Instant};

use super::take_matching;
use crate::app::{
    App, State,
    now_playing::lyrics::{FoundSung, merge_embedded_lyrics, shifted, sung_detail_as_picked},
    playback::{resolve::automix_key, sleep::Sleep},
};
use crate::{
    api::{self, Track, lyrics::Source},
    audio::{Sung, Transition},
    downloads,
    platform::network,
    settings::{self, Settings},
};

/// Time for the next stream to start downloading and its decoder to open. A
/// crossfade or Automix adds what the player holds back for it.
const GAPLESS_LEAD_SECS: f64 = 15.0;
/// Window before gapless lead to swap a video for its song version on metered links.
const METERED_SWAP_WINDOW_SECS: f64 = 3.0;

/// Songs whose sung spans are kept; past it only the current and next stay.
const SUNG_LIMIT: usize = 8;

/// Whether `next` follows `current` on its album, which is often written to
/// run straight on, so it is never faded into.
fn in_album_order(current: Option<&Track>, next: &Track) -> bool {
    current.is_some_and(|c| match (&c.album, &next.album) {
        (Some((a, _)), Some((b, _))) if a == b => match (c.track_nr, next.track_nr) {
            (Some(a), Some(b)) => a.checked_add(1) == Some(b),
            _ => true,
        },
        _ => false,
    })
}

/// How `next` follows `current`: album order and repeat-one under Automix loop straight on.
fn transition_for(
    setting: Transition,
    current: Option<&Track>,
    next: Option<&Track>,
) -> Transition {
    match next {
        Some(next)
            if !in_album_order(current, next)
                && (setting != Transition::Automix || current.is_none_or(|c| c.id != next.id)) =>
        {
            setting
        }
        _ => Transition::Gapless,
    }
}

/// How the next track comes in, read again as its stream arrives, so a
/// toggle meanwhile counts.
fn next_transition(state: &State) -> Transition {
    transition_for(
        state.settings.transition(),
        state.queue.current(),
        state.queue.peek_next(),
    )
}

/// "End of song" never advances, so sung spans only run whilst Automix is active.
fn is_automixing(state: &State) -> bool {
    state.sleep != Some(Sleep::EndOfSong) && next_transition(state) == Transition::Automix
}

/// True when metered playback sits inside the 3 s pre-gapless video-to-song swap window.
fn in_metered_swap_window(until_due: f64, speed: f32) -> bool {
    until_due > 0.0 && until_due <= METERED_SWAP_WINDOW_SECS * f64::from(speed)
}

/// Where the current and next songs are sung, for Automix alone, by the
/// panel's lyrics first, as they may have come since.
fn sung_for(state: &State, transition: Transition, next_id: &str) -> Sung {
    if transition != Transition::Automix {
        return Sung::default();
    }
    let lookup = |id: &str| {
        let kept = || state.sung_spans.get(id).cloned().flatten();
        state.lyrics.sung_detail(id).flatten().or_else(kept)
    };
    let current = state.queue.current().and_then(|t| lookup(&t.id));
    let next = lookup(next_id).map(|f| f.spans);
    let (current_spans, exact_ends) = match current {
        Some(found) => (Some(found.spans), found.exact_ends),
        None => (None, None),
    };
    Sung::new(current_spans, next, exact_ends)
}

/// Automix sung spans from disk; a hand-picked search record skips downloads and file tags.
fn sung_from_disk_cache(
    pick: settings::Pick,
    downloaded: Option<Vec<api::Lyrics>>,
    cached: Option<crate::lyrics_cache::CachedLyrics>,
    embedded: Option<api::Lyrics>,
) -> Option<Option<FoundSung>> {
    let has_record = pick.record_key().is_some();
    let embedded = (!has_record).then_some(embedded).flatten();
    if !has_record && let Some(found) = downloaded {
        let merged = merge_embedded_lyrics(found, embedded);
        return Some(sung_detail_as_picked(&merged, pick));
    }
    if let Some(entry) = cached
        && pick.matches_record(entry.record.as_ref())
    {
        let merged = merge_embedded_lyrics(entry.lyrics, embedded);
        if let Some(found) = sung_detail_as_picked(&merged, pick) {
            return Some(Some(found));
        }
        if entry.whole {
            return Some(None);
        }
        return None;
    }
    if let Some(file_lyrics) = embedded
        && let Some(found) = sung_detail_as_picked(&[file_lyrics], pick)
    {
        return Some(Some(found));
    }
    None
}

/// Checks downloads, persistent lyrics cache, and matched embedded lyrics off-thread.
/// `Ok(Some(spans))` is conclusive (`None` inside means confirmed untimed); `Ok(None)` missed.
async fn read_sung_from_disk(
    id: String,
    pick: settings::Pick,
    downloaded: bool,
    matched_file: Option<PathBuf>,
) -> api::Result<Option<Option<FoundSung>>> {
    let has_record = pick.record_key().is_some();
    let embedded = if has_record {
        None
    } else {
        match matched_file {
            Some(path) if crate::local::owns(&path) => {
                tokio::task::spawn_blocking(move || crate::local::lyrics(&path))
                    .await
                    .ok()
                    .flatten()
            }
            _ => None,
        }
    };
    if downloaded
        && !has_record
        && let Some(found) = downloads::read_lyrics(id.clone()).await
    {
        return Ok(sung_from_disk_cache(pick, Some(found), None, embedded));
    }
    let cached = tokio::task::spawn_blocking(move || crate::lyrics_cache::get(&id))
        .await
        .ok()
        .flatten();
    Ok(sung_from_disk_cache(pick, None, cached, embedded))
}

impl App {
    /// True when an upcoming music video is still waiting on its song-version lookup or resolve.
    fn awaits_song_version(&self, state: &State, track: &Track) -> bool {
        if !self.may_swap_in(state, track) {
            return false;
        }
        match state.song_versions.peek(&track.id) {
            None => true,
            Some(Some(song)) if !state.leaves_out(song) => {
                state.playback.prefetching.contains(&song.id)
            }
            _ => state.song_versions_looking.contains_key(&track.id),
        }
    }

    /// Replans a queued Automix transition once late-arriving lyrics reveal sung spans.
    pub(in crate::app) fn push_queued_sung(&self, id: &str) {
        let sung = {
            let state = self.state.borrow();
            let Some((queued_id, ..)) = &state.playback.queued else {
                return;
            };
            let current_id = state.queue.current().map(|t| t.id.as_str());
            if (id != queued_id && Some(id) != current_id) || !is_automixing(&state) {
                return;
            }
            sung_for(&state, Transition::Automix, queued_id)
        };
        self.player.update_next_sung(sung);
    }

    /// Looks up where the current and next songs are sung while the next
    /// would come in by Automix, checking panel/disk caches before network.
    pub(in crate::app) fn prefetch_sung(self: &Rc<Self>) {
        let (pushed, disk_checks, network_only) = {
            let mut guard = self.state.borrow_mut();
            let state = &mut *guard;
            let playing = [
                state.queue.current().cloned(),
                state.queue.peek_next().cloned(),
            ];
            let current_id = state.queue.current().map(|t| t.id.clone());
            let automix = is_automixing(state);
            let wanted = |id: &String| automix && playing.iter().flatten().any(|t| t.id == *id);
            // Disabling Automix, setting EndOfSong, or skipping aborts stale lookups at once.
            state.sung_fetching.retain(|id, (_, handle)| {
                let keep = wanted(id);
                if !keep {
                    handle.abort();
                    state.sung_spans.remove(id);
                }
                keep
            });
            state.sung_local_checked.retain(|id| wanted(id));
            if !state.playback.started || !automix {
                return;
            }
            if state.sung_spans.len() >= SUNG_LIMIT {
                state.sung_spans.retain(|id, _| wanted(id));
            }
            let network_allowed =
                !self.player.is_paused() && !self.skips_prefetch() && !network::offline();
            let mut pushed = Vec::new();
            let mut disk_checks = Vec::new();
            let mut network_only = Vec::new();
            for track in playing.into_iter().flatten() {
                // Episodes never Automix voice-avoid; an active panel fetch calls back when done.
                if track.is_episode() || state.lyrics.is_fetching(&track.id) {
                    continue;
                }
                // Panel lyrics outlive their cache and update or clear earlier non-guess spans.
                if let Some(kept) = state.lyrics.sung_detail(&track.id) {
                    let prev = state.sung_spans.get(&track.id);
                    let upgrade = prev.is_none()
                        || (kept.is_some() && prev != Some(&kept))
                        || (kept.is_none()
                            && prev.and_then(|o| o.as_ref()).is_some_and(|f| !f.guess));
                    if upgrade {
                        if let Some((_, handle)) = state.sung_fetching.remove(&track.id) {
                            handle.abort();
                        }
                        state.sung_local_checked.remove(&track.id);
                        state.sung_spans.insert(track.id.clone(), kept);
                        pushed.push(track.id.clone());
                    }
                    continue;
                }
                if !api::is_video_id(&track.id)
                    || state.sung_spans.contains_key(&track.id)
                    || state.sung_fetching.contains_key(&track.id)
                {
                    continue;
                }
                let is_next_only = current_id.as_deref() != Some(track.id.as_str());
                let awaits_version = is_next_only && self.awaits_song_version(state, &track);
                let allow_network = network_allowed
                    && (!is_next_only
                        || (self.prefetch_pending.borrow().is_none() && !awaits_version));
                let pick = state.lyrics.picks.get(&track.id);
                if state.sung_local_checked.contains(&track.id) {
                    if allow_network {
                        network_only.push((track.id.clone(), pick));
                    }
                    continue;
                }
                let downloaded = state.downloads.contains(&track.id);
                let matched = self.matched_local_file(&track);
                disk_checks.push((track.id.clone(), pick, downloaded, matched));
            }
            (pushed, disk_checks, network_only)
        };
        for id in pushed {
            self.push_queued_sung(&id);
        }
        for (id, pick, downloaded, matched) in disk_checks {
            self.spawn_sung_disk(id, pick, downloaded, matched);
        }
        for (id, pick) in network_only {
            self.spawn_sung_network(id, pick);
        }
    }

    fn spawn_sung_disk(
        self: &Rc<Self>,
        id: String,
        pick: settings::Pick,
        downloaded: bool,
        matched: Option<PathBuf>,
    ) {
        let work = read_sung_from_disk(id.clone(), pick.clone(), downloaded, matched);
        let task_id = Rc::new(Cell::new(None));
        let my_id = Rc::clone(&task_id);
        let key = id.clone();
        let handle = self.spawn(work, move |app, result| {
            let active = {
                let mut state = app.state.borrow_mut();
                take_matching(&mut state.sung_fetching, &id, my_id.get(), |(_, h)| h).is_some()
            };
            if !active {
                return;
            }
            // Abandon without poisoning `sung_local_checked` if the user changed lyric pick mid-read.
            let pick_changed = app.state.borrow().lyrics.picks.get(&id) != pick;
            if pick_changed {
                app.prefetch_sung();
                return;
            }
            if let Ok(Some(spans)) = result {
                {
                    let mut state = app.state.borrow_mut();
                    state.sung_local_checked.remove(&id);
                    state.sung_spans.insert(id.clone(), spans);
                }
                app.push_queued_sung(&id);
                return;
            }
            // Keep `sung_local_checked` even when network starts so aborting on Battery Saver skips disk.
            let still_allowed = {
                let mut state = app.state.borrow_mut();
                if !state.sung_spans.contains_key(&id) {
                    state.sung_local_checked.insert(id.clone());
                }
                let is_next_only = state.queue.current().is_none_or(|t| t.id != id);
                let in_play = !is_next_only || state.queue.peek_next().is_some_and(|t| t.id == id);
                let awaiting = is_next_only
                    && (app.prefetch_pending.borrow().is_some()
                        || state.song_versions_looking.contains_key(&id)
                        || state
                            .queue
                            .peek_next()
                            .filter(|t| t.id == id)
                            .is_some_and(|t| app.awaits_song_version(&state, t)));
                !app.player.is_paused()
                    && !app.skips_prefetch()
                    && !network::offline()
                    && state.playback.started
                    && is_automixing(&state)
                    && in_play
                    && !state.sung_spans.contains_key(&id)
                    && !awaiting
            };
            if still_allowed {
                app.spawn_sung_network(id, pick);
            }
        });
        task_id.set(Some(handle.id()));
        if let Some((_, old)) = self
            .state
            .borrow_mut()
            .sung_fetching
            .insert(key, (false, handle))
        {
            old.abort();
        }
    }

    fn spawn_sung_network(self: &Rc<Self>, id: String, pick: settings::Pick) {
        let api = self.api.clone();
        let ask_id = id.clone();
        let work = async move {
            // A guess with no source picked: the nudge may have been for another's.
            let by = pick.applied_to(Source::YouTube).seconds();
            (api.sung(&ask_id).await).map(|spans| {
                spans.map(|spans| FoundSung {
                    spans: shifted(spans, by),
                    guess: true,
                    exact_ends: None,
                })
            })
        };
        let task_id = Rc::new(Cell::new(None));
        let my_id = Rc::clone(&task_id);
        let key = id.clone();
        let handle = self.spawn(work, move |app, result| {
            let active = {
                let mut state = app.state.borrow_mut();
                take_matching(&mut state.sung_fetching, &id, my_id.get(), |(_, h)| h).is_some()
            };
            if !active {
                return;
            }
            let spans = result.unwrap_or_else(|e| {
                log::debug!("{id}: could not find where it is sung: {e}");
                None
            });
            {
                let mut state = app.state.borrow_mut();
                state.sung_local_checked.remove(&id);
                state.sung_spans.insert(id.clone(), spans);
            }
            app.push_queued_sung(&id);
        });
        task_id.set(Some(handle.id()));
        if let Some((_, old)) = self
            .state
            .borrow_mut()
            .sung_fetching
            .insert(key, (true, handle))
        {
            old.abort();
        }
    }

    pub(in crate::app) fn change_transition(self: &Rc<Self>, change: impl FnOnce(&mut Settings)) {
        self.update_settings(change);
        self.follow_automix_models();
        // A track queued with the old setting is queued again.
        self.unqueue_next();
        self.prefetch_sung();
    }

    /// Drops the track queued in the player, keeping its stream as prefetched.
    pub(in crate::app) fn unqueue_next(&self) {
        self.state.borrow_mut().playback.unqueue();
        self.player.clear_next();
    }

    /// Runs every tick, so it copies nothing until a track is due.
    pub(in crate::app) fn update_gapless(self: &Rc<Self>, position: f64) {
        let modelling_lead = self.automix_models_lead();
        let (stale, swap_video, due, generation, episode) = {
            let mut state = self.state.borrow_mut();
            if state.is_playing_story_soundtrack() || state.sleep == Some(Sleep::EndOfSong) {
                return;
            }
            let transition = next_transition(&state);
            let modelling = state.settings.automix && modelling_lead;
            let speed = state.speed();
            // Opening takes clock time; what is held is in song time.
            let lead = GAPLESS_LEAD_SECS * f64::from(speed) + transition.hold_secs_for(modelling);
            // The network is asked last, as this runs every tick.
            let swap_video = if state.playback.started
                && state.playback.duration > 0.0
                && let Some(next) = state.queue.peek_next()
                && next.video
                && state.playback.version_tried.as_deref() != Some(next.id.as_str())
                && state.playback.queue_tried.as_deref() != Some(next.id.as_str())
                && in_metered_swap_window(state.playback.duration - position - lead, speed)
                && !self.saving_power.get()
                && network::metered()
                && !network::offline()
            {
                let video = next.clone();
                state.playback.version_tried = Some(video.id.clone());
                self.may_swap_in(&state, &video).then_some(video)
            } else {
                None
            };
            let playback = &state.playback;
            let next = state.queue.peek_next();
            let next_id = next.map(|t| t.id.as_str());
            let stale = playback
                .queued
                .as_ref()
                .is_some_and(|(id, ..)| next_id != Some(id.as_str()));
            let near_end = playback.started
                && playback.duration > 0.0
                && playback.duration - position <= lead
                && (playback.queued.is_none() || stale);
            // One still prefetching is taken from `prefetched` once it lands.
            let due = next
                .filter(|t| {
                    near_end
                        && playback.queue_tried.as_deref() != Some(t.id.as_str())
                        && !playback.prefetching.contains(&t.id)
                })
                .cloned();
            // Only resolved ahead, never queued, as `start_current` gives an
            // episode or a long track its place and a show its speed.
            let episode = due
                .as_ref()
                .is_some_and(|t| t.is_episode() || state.episodes.place(&t.id).is_some())
                || state.queue.current().is_some_and(Track::is_episode);
            (stale, swap_video, due, playback.generation, episode)
        };
        if let Some(video) = swap_video {
            self.swap_in_song_version(&video);
        }
        if stale {
            self.unqueue_next();
        }
        let Some(next_track) = due else {
            return;
        };
        let next_id = next_track.id.clone();
        // On repeat-one, the player's download plays again.
        let held = self.held_stream(&next_id);
        let prefetched = {
            let playback = &mut self.state.borrow_mut().playback;
            playback.queue_tried = Some(next_id.clone());
            held.or_else(|| playback.take_prefetched(&next_id))
        };
        // Kept with the stream, so one put back stays only as fresh as it was.
        let resolved_at = prefetched.as_ref().map_or_else(Instant::now, |(_, at)| *at);
        let prefetched = prefetched.map(|(stream, _)| stream);
        let resolve = self.resolve_future(&next_track, prefetched, false);
        self.spawn(resolve, move |app, result| {
            let (current, still_next) = {
                let state = app.state.borrow();
                let current = state.playback.generation == generation;
                let next = current
                    && state.sleep != Some(Sleep::EndOfSong)
                    && state.queue.peek_next().is_some_and(|t| t.id == next_id);
                (current, next)
            };
            match result {
                Ok(mut stream) if still_next && !episode => {
                    let (transition, sung, item_id) = {
                        let mut state = app.state.borrow_mut();
                        let transition = next_transition(&state);
                        let sung = sung_for(&state, transition, &next_id);
                        let item_id = state.playback.alloc_item_id();
                        (transition, sung, item_id)
                    };
                    app.player.queue_next_cached(
                        app.stream_spec(&next_id, &mut stream, 0.0, item_id),
                        transition,
                        sung,
                        automix_key(&next_id, &stream),
                    );
                    let playback = &mut app.state.borrow_mut().playback;
                    playback.queued = Some((next_id, stream, resolved_at));
                    playback.queued_item_id = Some(item_id);
                    playback.queued_failed = false;
                    playback.prune_refreshed_clients();
                }
                // Kept, so Play after the sleep timer's stop, or the episode
                // loading as this ends, doesn't ask again.
                Ok(stream) if current => {
                    let playback = &mut app.state.borrow_mut().playback;
                    playback.store_prefetched_at(next_id, stream, resolved_at, None, false);
                }
                Ok(_) => {}
                Err(e) => log::debug!("could not queue the next track: {e}"),
            }
        });
    }

    /// The queued track became audible: move the queue on and show it,
    /// without loading anything.
    pub(in crate::app) fn advance_gapless(self: &Rc<Self>) {
        let queued = {
            let playback = &mut self.state.borrow_mut().playback;
            playback.queued.take().map(|(id, stream, resolved_at)| {
                let item_id = playback.queued_item_id.take().unwrap_or(0);
                (id, stream, resolved_at, item_id)
            })
        };
        let Some((id, stream, resolved_at, item_id)) = queued else {
            return;
        };
        // A trimmed tail can advance before the last 30 s, so this ending counts too.
        self.mark_ended();
        let current = self.state.borrow_mut().queue.advance(false).cloned();
        if current.is_some() {
            self.sleep_song_finished();
        }
        let Some(track) = current.filter(|t| t.id == id) else {
            // The queue changed under the player; play what it says now.
            self.start_current();
            return;
        };
        {
            let mut state = self.state.borrow_mut();
            let playback = &mut state.playback;
            playback.generation += 1;
            playback.started = true;
            playback.failures = 0;
            playback.duration = track.seconds();
            playback.requested_at = None;
            playback.queue_tried = None;
            playback.version_tried = None;
            playback.resume = None;
            playback.reopen = None;
            playback.playing_item_id = item_id;
            playback.playing_from_memory_copy = false;
            playback.prune_refreshed_clients();
            if playback.exhausted_autoplay_seed.as_deref() != Some(track.id.as_str()) {
                playback.exhausted_autoplay_seed = None;
            }
        }
        self.flush_pending_radio();
        self.clear_deferred();
        self.present(&track, 0.0);
        let story = self.is_playing_story_soundtrack();
        if !story {
            self.record_play();
        }
        self.show_stream(&stream);
        (self.state.borrow_mut().playback).set_playing(id, stream, resolved_at);
        self.refresh_stats();
        self.show_loading(false);
        self.update_media_state();
        if !story {
            self.maybe_schedule_automix_save();
            self.check_sponsorblock(0.0);
            self.prefetch_next();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: &str, album: Option<&str>, track_nr: Option<u16>) -> Track {
        Track {
            id: id.into(),
            album: album.map(|album_id| (album_id.into(), "Album".into())),
            track_nr,
            ..Default::default()
        }
    }

    #[test]
    fn runs_an_album_on_without_fading() {
        let first = track("t1", Some("a"), Some(1));
        assert!(in_album_order(
            Some(&first),
            &track("t2", Some("a"), Some(2))
        ));
        assert!(
            in_album_order(Some(&first), &track("t3", Some("a"), None)),
            "numbers unknown, assumed in order"
        );
    }

    #[test]
    fn fades_between_anything_else() {
        let first = track("t1", Some("a"), Some(1));
        assert!(
            !in_album_order(Some(&first), &track("t5", Some("a"), Some(5))),
            "shuffled"
        );
        assert!(!in_album_order(
            Some(&first),
            &track("t2", Some("b"), Some(2))
        ));
        assert!(!in_album_order(
            Some(&track("u1", None, None)),
            &track("u2", None, None)
        ));
        assert!(!in_album_order(None, &first));
        assert!(!in_album_order(
            Some(&track("max", Some("a"), Some(u16::MAX))),
            &track("zero", Some("a"), Some(0))
        ));
    }

    #[test]
    fn loops_repeat_one_straight_on_under_automix() {
        let song = track("same", None, None);
        let other = track("other", None, None);
        assert_eq!(
            transition_for(Transition::Automix, Some(&song), Some(&song)),
            Transition::Gapless,
            "repeat-one loops gapless rather than Automixing into itself"
        );
        let crossfade = Transition::Crossfade(4.0, crate::audio::FadeCurve::Smooth);
        assert_eq!(
            transition_for(crossfade, Some(&song), Some(&song)),
            crossfade,
            "explicit crossfade setting still applies on repeat-one"
        );
        assert_eq!(
            transition_for(Transition::Automix, Some(&song), Some(&other)),
            Transition::Automix
        );
        assert_eq!(
            transition_for(Transition::Automix, None, Some(&song)),
            Transition::Automix
        );
        assert_eq!(
            transition_for(Transition::Automix, Some(&song), None),
            Transition::Gapless
        );
    }

    fn timed_lyrics(source: &str, start: f64, end: f64) -> api::Lyrics {
        api::Lyrics {
            lines: vec!["Line".into()],
            starts: vec![start],
            ends: vec![end],
            source: source.into(),
            ..api::Lyrics::default()
        }
    }

    fn plain_lyrics(source: &str) -> api::Lyrics {
        api::Lyrics {
            lines: vec!["Plain".into()],
            source: source.into(),
            ..api::Lyrics::default()
        }
    }

    #[test]
    fn disk_sung_cache_honours_hand_picked_search_record() {
        let record_pick = settings::Pick {
            source: Some(Source::Lrclib),
            record: Some("42".into()),
            ..Default::default()
        };
        let download_lyrics = vec![timed_lyrics("Source: LRCLIB", 1.0, 3.0)];
        let embedded = Some(timed_lyrics(api::lyrics::FROM_FILE, 2.0, 4.0));

        // hand-picked record skips downloaded lyrics, embedded tags, and untagged or mismatched cache entries
        let untagged = crate::lyrics_cache::CachedLyrics {
            fetched_at: 1,
            whole: true,
            record: None,
            lyrics: vec![timed_lyrics("Source: LRCLIB", 5.0, 7.0)],
        };
        assert_eq!(
            sung_from_disk_cache(
                record_pick.clone(),
                Some(download_lyrics.clone()),
                Some(untagged),
                embedded.clone(),
            ),
            None
        );

        let wrong_record = crate::lyrics_cache::CachedLyrics {
            fetched_at: 1,
            whole: true,
            record: Some((Source::Lrclib, "99".into())),
            lyrics: vec![timed_lyrics("Source: LRCLIB", 5.0, 7.0)],
        };
        assert_eq!(
            sung_from_disk_cache(record_pick.clone(), None, Some(wrong_record), None),
            None
        );

        // matching record returns its timed spans, or confirmed untimed when whole
        let matching_timed = crate::lyrics_cache::CachedLyrics {
            fetched_at: 1,
            whole: true,
            record: Some((Source::Lrclib, "42".into())),
            lyrics: vec![timed_lyrics("Source: LRCLIB", 10.0, 12.0)],
        };
        assert_eq!(
            sung_from_disk_cache(
                record_pick.clone(),
                None,
                Some(matching_timed.clone()),
                None
            ),
            Some(Some(FoundSung {
                spans: vec![10.0..12.0],
                guess: false,
                exact_ends: None,
            }))
        );

        let matching_plain = crate::lyrics_cache::CachedLyrics {
            fetched_at: 1,
            whole: true,
            record: Some((Source::Lrclib, "42".into())),
            lyrics: vec![plain_lyrics("Source: LRCLIB")],
        };
        assert_eq!(
            sung_from_disk_cache(record_pick, None, Some(matching_plain), None),
            Some(None)
        );

        // automatic pick rejects a searched-record cache entry and falls back to normal sources
        assert_eq!(
            sung_from_disk_cache(settings::Pick::default(), None, Some(matching_timed), None),
            None
        );
        assert_eq!(
            sung_from_disk_cache(settings::Pick::default(), Some(download_lyrics), None, None,),
            Some(Some(FoundSung {
                spans: vec![1.0..3.0],
                guess: false,
                exact_ends: None,
            }))
        );
    }

    #[test]
    fn finds_the_metered_swap_window() {
        assert!(!in_metered_swap_window(0.0, 1.0));
        assert!(!in_metered_swap_window(-0.5, 1.0));
        assert!(in_metered_swap_window(3.0, 1.0));
        assert!(!in_metered_swap_window(3.1, 1.0));
        // Higher playback speed widens the song-time window proportionally.
        assert!(in_metered_swap_window(4.5, 1.5));
        assert!(!in_metered_swap_window(4.6, 1.5));
    }
}
