//! Music videos play as their song versions, which have Premium formats. The
//! song is swapped in only once its own stream is ready, so nothing waits for it.

use std::{cell::Cell, rc::Rc, time::Duration};

use super::{parse_prefetch_key, swap_prefetch_key, take_matching_handle};
use crate::{
    api::Track,
    app::{App, State},
    audio_cache::AudioCache,
    settings,
};

/// Debounce before persisting `song-versions-2.json` to disk.
const SONG_VERSIONS_SAVE_AFTER: Duration = Duration::from_secs(5);

/// True when Windows reports no internet access; false when online or unknown.
fn is_offline() -> bool {
    crate::platform::network::offline()
}

fn keep_original_offline(
    orig_local: bool,
    picked_local: bool,
    offline: impl FnOnce() -> bool,
) -> bool {
    orig_local && !picked_local && offline()
}

/// What a start YouTube refused does next.
#[derive(Debug, PartialEq)]
enum Refused {
    /// Plays this song version in the video's place.
    Swap(Track),
    LookUp,
    Fail,
}

/// Only a music video refused for good, not picked by hand or downloaded, and
/// only online; `known` is the remembered lookup, if any.
fn refused_plan(
    video: &Track,
    refused: bool,
    chosen: bool,
    known: Option<Option<Track>>,
    leaves_out: impl FnOnce(&Track) -> bool,
    offline: impl FnOnce() -> bool,
) -> Refused {
    if !video.video || !refused || chosen || offline() {
        return Refused::Fail;
    }
    match known {
        // A song, so a refusal of it too can't come back here.
        Some(Some(song)) if !song.video && !leaves_out(&song) => Refused::Swap(song),
        Some(_) => Refused::Fail,
        None => Refused::LookUp,
    }
}

/// Records a confirmed lookup in the persistent LRU; transient errors stay uncached.
fn record_song_version_result(
    cache: &mut settings::SongVersionsCache,
    dirty: &mut bool,
    video_id: String,
    result: Result<Option<Track>, String>,
) -> Result<Option<Track>, String> {
    if let Ok(song) = &result {
        cache.put(video_id, song.clone());
        *dirty = true;
    }
    result
}

impl App {
    /// Replaces `track` across the queue with any hand-picked version, unless
    /// we're offline and only the original is held locally.
    pub(in crate::app) fn with_picked_version(self: &Rc<Self>, track: Track) -> Track {
        let Some(picked) = self.state.borrow().versions.version(&track.id).cloned() else {
            return track;
        };
        let cache = AudioCache::default();
        let orig_local = self.plays_offline(&track, &cache);
        let picked_local = self.plays_offline(&picked, &cache);
        if keep_original_offline(orig_local, picked_local, is_offline) {
            return track;
        }
        let rows = self
            .state
            .borrow_mut()
            .queue
            .replace(|t| t.id == track.id, &picked);
        if !rows.is_empty() {
            self.refresh_queue_rows(&rows);
        }
        picked
    }

    /// Whether `track` plays with no network: a local file, a download, the
    /// user's own FLAC or a whole copy in the audio cache. In-memory checks only.
    pub(in crate::app) fn plays_offline(&self, track: &Track, cache: &AudioCache) -> bool {
        track.is_local()
            || self.state.borrow().downloads.contains(&track.id)
            || cache.is_ready_complete(&track.id)
            || self.has_own_flac(track)
    }

    /// Whether `video` may play as its song version: not playing, downloaded,
    /// picked by hand or matched to the user's own file.
    pub(in crate::app) fn may_swap(&self, video: &Track) -> bool {
        self.may_swap_in(&self.state.borrow(), video)
    }

    /// `may_swap` under a borrow the caller already holds.
    pub(in crate::app) fn may_swap_in(&self, state: &State, video: &Track) -> bool {
        video.video
            && !state.queue.current().is_some_and(|t| t.id == video.id)
            && !state.downloads.contains(&video.id)
            && !state.versions.is_picked(&video.id)
            && !self.has_own_flac(video)
    }

    /// True if `song` already has a matched local file ready on disk.
    pub(super) fn has_own_flac(&self, song: &Track) -> bool {
        if !crate::api::is_video_id(&song.id) || self.own_flacs_failed.borrow().contains(&song.id) {
            return false;
        }
        self.own_flacs
            .borrow()
            .as_ref()
            .is_some_and(|(_, matches)| matches.find(song).is_some())
    }

    /// Aborts every in-flight video-to-song lookup except `keep`.
    pub(super) fn cancel_song_version_lookups(&self, keep: Option<&str>) {
        self.state
            .borrow_mut()
            .song_versions_looking
            .retain(|id, handle| {
                let retain = keep == Some(id.as_str());
                if !retain {
                    handle.abort();
                }
                retain
            });
    }

    /// Returns at once; the queue changes once the song version resolves.
    /// Only for a video `may_swap` allows.
    pub(in crate::app) fn swap_in_song_version(self: &Rc<Self>, next: &Track) {
        let known = {
            let mut state = self.state.borrow_mut();
            match state.song_versions.get(&next.id) {
                Some(Some(song)) => song.clone(),
                Some(None) => return,
                None => {
                    if state.song_versions_looking.contains_key(&next.id) {
                        return;
                    }
                    drop(state);
                    self.look_up_song_version(next.clone());
                    return;
                }
            }
        };
        self.prefetch_song_version(next.clone(), known);
    }

    fn look_up_song_version(self: &Rc<Self>, video: Track) {
        self.cancel_song_version_lookups(Some(&video.id));
        let api = self.api.clone();
        let id = video.id.clone();
        let insert_id = video.id.clone();
        let lookup_video = video.clone();
        let task_id = Rc::new(Cell::new(None));
        let my_id = Rc::clone(&task_id);
        let handle = self.spawn(
            async move { api.song_version(&lookup_video).await },
            move |app, result| {
                let active = {
                    let mut state = app.state.borrow_mut();
                    take_matching_handle(&mut state.song_versions_looking, &id, my_id.get())
                };
                if !active {
                    return;
                }
                match app.record_song_version(id.clone(), result) {
                    Ok(song) => {
                        let (usable, is_next) = {
                            let state = app.state.borrow();
                            let is_next = state.queue.peek_next().is_some_and(|t| t.id == id);
                            let usable = song
                                .filter(|s| !state.versions.is_picked(&id) && !state.leaves_out(s));
                            (usable, is_next)
                        };
                        if let Some(song) = usable {
                            app.prefetch_song_version(video, song);
                        } else if is_next {
                            app.prefetch_resolved_next();
                        } else {
                            app.prefetch_sung();
                        }
                    }
                    Err(e) => {
                        log::debug!("{id}: could not look for a song version: {e}");
                        if app
                            .state
                            .borrow()
                            .queue
                            .peek_next()
                            .is_some_and(|t| t.id == id)
                        {
                            app.prefetch_resolved_next();
                        } else {
                            app.prefetch_sung();
                        }
                    }
                }
            },
        );
        task_id.set(Some(handle.id()));
        self.state
            .borrow_mut()
            .song_versions_looking
            .insert(insert_id, handle);
    }

    /// Until the song's stream resolves, the queue keeps the video and its stream.
    fn prefetch_song_version(self: &Rc<Self>, video: Track, song: Track) {
        // Asks about the song with the video attached, so a yes takes both out.
        if !self.skips_prefetch() && self.check_ai_label(&video, false) {
            return;
        }
        let local_ready = self.has_own_flac(&song) || self.held_stream(&song.id).is_some();
        let (skip_swap, is_next_video, ready, already_prefetching) = {
            let state = self.state.borrow();
            let skip = state.versions.is_picked(&video.id) || state.leaves_out(&song);
            let is_next = state.queue.peek_next().is_some_and(|t| t.id == video.id);
            let ready = local_ready
                || state.downloads.contains(&song.id)
                || state.playback.has_prefetched(&song.id);
            let prefetching = state.playback.prefetching.contains(&song.id);
            (skip, is_next, ready, prefetching)
        };
        if skip_swap {
            if is_next_video {
                self.prefetch_resolved_next();
            }
            return;
        }
        if ready {
            let swapped = self.put_song_version(&video.id, &song);
            let target = if swapped {
                song.id.as_str()
            } else {
                video.id.as_str()
            };
            if self
                .state
                .borrow()
                .queue
                .peek_next()
                .is_some_and(|t| t.id == target)
            {
                self.prefetch_resolved_next();
            }
            return;
        }
        let swap_key = swap_prefetch_key(&video.id, &song.id);
        if self.prefetch_handles.borrow().contains_key(&swap_key) {
            return;
        }
        if already_prefetching {
            // Supersede any non-swap prefetch for `song.id` so the video swap still runs.
            let mut aborted_handle = false;
            self.prefetch_handles.borrow_mut().retain(|key, handle| {
                let (_, target) = parse_prefetch_key(key);
                if target == song.id.as_str() {
                    handle.abort();
                    aborted_handle = true;
                    false
                } else {
                    true
                }
            });
            if aborted_handle {
                self.state
                    .borrow_mut()
                    .playback
                    .prefetching
                    .remove(&song.id);
            }
            if self.state.borrow().playback.prefetching.contains(&song.id) {
                self.forget_guess();
            }
        }
        self.state
            .borrow_mut()
            .playback
            .prefetching
            .insert(song.id.clone());
        let resolve = self.resolve_future(&song, None, false);
        let callback_key = swap_key.clone();
        let task_id = Rc::new(Cell::new(None));
        let my_id = Rc::clone(&task_id);
        let handle = self.spawn(resolve, move |app, result| {
            let active = take_matching_handle(
                &mut app.prefetch_handles.borrow_mut(),
                &callback_key,
                my_id.get(),
            );
            if !active {
                return;
            }
            app.state.borrow_mut().playback.prefetching.remove(&song.id);
            let stream = match result {
                Ok(stream) => stream,
                // Fall back to prefetching the video if the song version fails to resolve.
                Err(e) => {
                    log::debug!("{}: the song version did not resolve: {e}", song.id);
                    if app
                        .state
                        .borrow()
                        .queue
                        .peek_next()
                        .is_some_and(|t| t.id == video.id)
                    {
                        app.prefetch_resolved_next();
                    }
                    return;
                }
            };
            // Kept only once the song is in the queue, which the video may
            // have left, or started playing, meanwhile.
            if app.put_song_version(&video.id, &song) {
                app.warm_stream(&stream);
                app.state
                    .borrow_mut()
                    .playback
                    .store_prefetched(song.id.clone(), stream, None);
                if app
                    .state
                    .borrow()
                    .queue
                    .peek_next()
                    .is_some_and(|t| t.id == song.id)
                {
                    app.prefetch_resolved_next();
                }
            } else if app
                .state
                .borrow()
                .queue
                .peek_next()
                .is_some_and(|t| t.id == video.id)
            {
                app.prefetch_resolved_next();
            }
        });
        task_id.set(Some(handle.id()));
        if let Some(old) = self.prefetch_handles.borrow_mut().insert(swap_key, handle) {
            old.abort();
        }
    }

    /// Never swaps a video already playing, manually picked, or blocked. Returns whether it swapped.
    fn put_song_version(self: &Rc<Self>, video_id: &str, song: &Track) -> bool {
        {
            let state = self.state.borrow();
            if state.queue.current().is_some_and(|t| t.id == video_id)
                || state.versions.is_picked(video_id)
                || state.leaves_out(song)
            {
                return false;
            }
        }
        self.replace_with_song(video_id, song)
    }

    /// Puts `song` wherever `video_id` sits in the queue. Returns whether any did.
    fn replace_with_song(self: &Rc<Self>, video_id: &str, song: &Track) -> bool {
        let rows = {
            let mut state = self.state.borrow_mut();
            let rows = state.queue.replace(|t| t.id == video_id, song);
            if !rows.is_empty() {
                state.playback.prefetched.remove(video_id);
            }
            rows
        };
        if rows.is_empty() {
            return false;
        }
        log::info!("{video_id}: playing its song version, {}", song.id);
        self.refresh_queue_rows(&rows);
        true
    }

    /// A music video YouTube refused plays its song version instead, looked up
    /// once if not known; anything else fails as before.
    pub(super) fn resolve_refused(self: &Rc<Self>, video: Track, error: String) {
        // Most errors are neither, so fail them before cloning the cached song.
        if !video.video || crate::streams::refusal(&video.id).is_ok() {
            return self.playback_failed(&video.title, &error);
        }
        let known = (self.state.borrow().song_versions.peek(&video.id)).map(|s| s.cloned());
        self.play_refused(video, error, known);
    }

    fn play_refused(self: &Rc<Self>, video: Track, error: String, known: Option<Option<Track>>) {
        let plan = {
            let state = self.state.borrow();
            let chosen = state.versions.is_picked(&video.id) || state.downloads.contains(&video.id);
            let refused = crate::streams::refusal(&video.id).is_err();
            refused_plan(
                &video,
                refused,
                chosen,
                known,
                |s| state.leaves_out(s),
                is_offline,
            )
        };
        match plan {
            Refused::Swap(song) => {
                if !self.replace_with_song(&video.id, &song) {
                    return self.playback_failed(&video.title, &error);
                }
                {
                    let playback = &mut self.state.borrow_mut().playback;
                    if playback.picked == video.id {
                        song.id.clone_into(&mut playback.picked);
                    }
                }
                self.start_current();
            }
            Refused::LookUp => self.look_up_refused(video, error),
            Refused::Fail => self.playback_failed(&video.title, &error),
        }
    }

    fn look_up_refused(self: &Rc<Self>, video: Track, error: String) {
        let generation = {
            let mut state = self.state.borrow_mut();
            // This lookup answers for it.
            if let Some(old) = state.song_versions_looking.remove(&video.id) {
                old.abort();
            }
            state.playback.generation
        };
        let api = self.api.clone();
        let asked = video.clone();
        self.spawn(
            async move { api.song_version(&asked).await },
            move |app, result| {
                let found = app.record_song_version(video.id.clone(), result);
                let current = {
                    let state = app.state.borrow();
                    state.playback.generation == generation
                        && state.queue.current().is_some_and(|t| t.id == video.id)
                };
                if !current {
                    return;
                }
                match found {
                    Ok(song) => app.play_refused(video, error, Some(song)),
                    Err(e) => {
                        log::debug!("{}: could not look for a song version: {e}", video.id);
                        app.playback_failed(&video.title, &error);
                    }
                }
            },
        );
    }

    /// Remembers a lookup's answer, saved soon; an error stays unremembered.
    fn record_song_version(
        self: &Rc<Self>,
        video_id: String,
        result: Result<Option<Track>, String>,
    ) -> Result<Option<Track>, String> {
        let result = {
            let mut state = self.state.borrow_mut();
            let crate::app::State {
                song_versions,
                song_versions_dirty,
                ..
            } = &mut *state;
            record_song_version_result(song_versions, song_versions_dirty, video_id, result)
        };
        if result.is_ok() {
            self.save_song_versions_soon();
        }
        result
    }

    fn save_song_versions_soon(self: &Rc<Self>) {
        self.after(&self.song_versions_timer, SONG_VERSIONS_SAVE_AFTER, |app| {
            app.save_song_versions_in_background()
        });
    }

    fn take_unsaved_song_versions(&self) -> Option<Vec<(String, Option<Track>)>> {
        let mut state = self.state.borrow_mut();
        std::mem::take(&mut state.song_versions_dirty).then(|| state.song_versions.snapshot())
    }

    fn save_song_versions_in_background(self: &Rc<Self>) {
        let Some(entries) = self.take_unsaved_song_versions() else {
            return;
        };
        let ticket = settings::SONG_VERSIONS_SAVES.ticket();
        let save = self
            .rt
            .spawn_blocking(move || settings::SongVersionsCache::save_entries(ticket, &entries));
        self.spawn(save, |app, saved| {
            if !matches!(saved, Ok(true)) {
                app.state.borrow_mut().song_versions_dirty = true;
            }
        });
    }

    /// Flushes any unsaved video-to-song mappings synchronously on exit.
    pub(in crate::app) fn save_song_versions_now(&self) {
        self.song_versions_timer.stop();
        let Some(entries) = self.take_unsaved_song_versions() else {
            return;
        };
        settings::SongVersionsCache::save_entries(settings::SONG_VERSIONS_SAVES.ticket(), &entries);
    }

    /// Picks `picked` to play in place of `original` from now on.
    pub(in crate::app) fn pick_song_version(self: &Rc<Self>, original: Track, picked: Track) {
        let (rows, playing) = {
            let mut state = self.state.borrow_mut();
            let (base, active) = state.versions.resolve(&original);
            let (base, old_id) = (base.clone(), active.id.clone());
            if picked.id == old_id {
                return;
            }
            state.versions.pick(picked.clone(), base);
            state.versions_dirty = true;
            let playing = state.queue.current().is_some_and(|t| t.id == old_id);
            let rows = state.queue.replace(|t| t.id == old_id, &picked);
            if !rows.is_empty() {
                state.playback.prefetched.remove(&old_id);
            }
            if playing {
                state.playback.chosen(&picked.id);
            }
            (rows, playing)
        };
        self.persist_soon();
        if !rows.is_empty() {
            self.refresh_queue_rows(&rows);
        }
        if playing {
            self.wake_from_sleep_fade();
            self.start_current();
        } else if !rows.is_empty() {
            self.unqueue_next();
            self.prefetch_next();
        }
    }

    /// Reverts a hand-picked song version back to its original.
    pub(in crate::app) fn revert_song_version(self: &Rc<Self>, video_id: &str) {
        let original = {
            let state = self.state.borrow();
            state
                .versions
                .original_of(video_id)
                .or_else(|| {
                    state
                        .versions
                        .version(video_id)
                        .and_then(|v| state.versions.original_of(&v.id))
                })
                .cloned()
        };
        if let Some(original) = original {
            self.pick_song_version(original.clone(), original);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_local_original_when_offline_and_picked_is_remote() {
        assert!(keep_original_offline(true, false, || true));
        assert!(!keep_original_offline(true, false, || false));
        assert!(!keep_original_offline(true, true, || {
            panic!("offline check skipped when picked is also local")
        }));
        assert!(!keep_original_offline(false, false, || {
            panic!("offline check skipped when original isn't local")
        }));
    }

    #[test]
    fn a_refused_music_video_plays_its_song_and_nothing_else_does() {
        let track = |id: &str, video| Track {
            id: id.into(),
            video,
            ..Default::default()
        };
        let (video, song) = (track("v", true), track("s", false));
        let plan = |video: &Track, refused, chosen, known: Option<Option<Track>>, offline| {
            refused_plan(video, refused, chosen, known, |_| false, || offline)
        };
        assert_eq!(
            plan(&video, true, false, Some(Some(song.clone())), false),
            Refused::Swap(song.clone())
        );
        assert_eq!(plan(&video, true, false, None, false), Refused::LookUp);
        let fails = |video: &Track, refused, chosen, known, offline| {
            plan(video, refused, chosen, known, offline) == Refused::Fail
        };
        assert!(fails(&video, true, false, Some(None), false), "no song");
        let other = Some(Some(track("v2", true)));
        assert!(fails(&video, true, false, other, false), "a video too");
        assert!(fails(&song, true, false, None, false), "a refused song");
        assert!(fails(&video, false, false, None, false), "not refused");
        assert!(fails(&video, true, true, None, false), "picked or kept");
        assert!(fails(&video, true, false, None, true), "offline");
        let blocked = refused_plan(&video, true, false, Some(Some(song)), |_| true, || false);
        assert_eq!(blocked, Refused::Fail, "its song is blocked");
    }

    #[test]
    fn caches_confirmed_song_versions_without_poisoning_on_transient_errors() {
        let mut cache = settings::SongVersionsCache::default();
        let mut dirty = false;

        // Transient failure leaves the cache untouched so a later play retries.
        assert!(
            record_song_version_result(
                &mut cache,
                &mut dirty,
                "vid1".into(),
                Err("offline".into())
            )
            .is_err()
        );
        assert!(cache.peek("vid1").is_none());
        assert!(!dirty);

        // Confirmed absence persists as Known(None).
        assert_eq!(
            record_song_version_result(&mut cache, &mut dirty, "vid2".into(), Ok(None)).unwrap(),
            None
        );
        assert_eq!(cache.peek("vid2"), Some(None));
        assert!(dirty);

        // Confirmed song persists and is retrievable.
        dirty = false;
        let song = Track {
            id: "song1".into(),
            title: "Song 1".into(),
            ..Default::default()
        };
        assert_eq!(
            record_song_version_result(
                &mut cache,
                &mut dirty,
                "vid1".into(),
                Ok(Some(song.clone()))
            )
            .unwrap()
            .map(|t| t.id),
            Some("song1".into())
        );
        assert_eq!(
            cache.peek("vid1").flatten().map(|t| t.id.as_str()),
            Some("song1")
        );
        assert!(dirty);
    }
}
