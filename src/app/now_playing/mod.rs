//! What shows the playing track: the player bar, the queue and lyrics
//! panel, the media overlay and Discord.

pub(super) mod lyric_card;
mod lyric_extras;
mod lyric_video;
pub(super) mod lyrics;
pub(super) mod mini;
pub(super) mod motion;
pub(super) mod queue_model;
pub(super) mod queue_panel;
pub(super) mod related;
pub(super) mod replays;

use std::{
    cell::RefCell,
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant},
};

use slint::{ComponentHandle, Image, Timer, TimerMode};

use super::{App, playback::DeferredStart, s};
use crate::{
    Api as ApiGlobal, AppWindow, api::Track, images, platform::media_controls::Controls, presence,
    streams::ResolvedStream,
};

/// The player-bar badge text. Premium formats show YouTube's nominal 256
/// kbps; others show the stream's bitrate.
fn quality_label(stream: &ResolvedStream) -> String {
    let codec = stream.codec.to_uppercase();
    match stream.itag {
        774 | 141 => format!("{codec} 256"),
        // A local file's, which isn't measured.
        _ if stream.bitrate_kbps <= 0.0 => codec,
        _ => format!("{codec} {}", stream.bitrate_kbps.round()),
    }
}

/// How far the overlay may run from the sound before it's told again.
const MAX_DRIFT_SECS: f64 = 1.0;
/// Song time a seek gets to land before the player's place counts.
const SETTLE_SECS: f64 = 2.0;

/// Whether `sent`, `since` song seconds on, is over a second off `position`.
fn drifted(sent: f64, since: f64, position: f64) -> bool {
    since >= SETTLE_SECS && (sent + since - position).abs() > MAX_DRIFT_SECS
}

/// Caps SMTC cover upgrades to tier 1 (`images::PLAYER`) while metered.
fn effective_media_thumb_tier(tier: u8, metered: bool) -> u8 {
    if metered { tier.min(1) } else { tier }
}

// Batches same-turn SMTC `display_updater.Update()` calls into one 0 ms UI flush.
fn schedule_media_flush(media: &Rc<RefCell<Option<Controls>>>, timer: &Rc<Timer>) {
    if timer.running() {
        return;
    }
    let media = Rc::clone(media);
    timer.start(TimerMode::SingleShot, Duration::ZERO, move || {
        if let Some(media) = media.borrow_mut().as_mut() {
            media.flush_display();
        }
    });
}
/// Discord gets no progress while a song is starting, or while a Cast receiver loads.
fn presence_buffering(casting: bool, np_loading: bool, started: bool, paused: bool) -> bool {
    !paused && (!started || (casting && np_loading))
}

/// The rating owed once sound starts, and whether to load it now instead.
fn next_owed_rating(
    owed: Option<u64>,
    new_song: bool,
    defer: bool,
    signed_in: bool,
    rating_generation: u64,
) -> (Option<u64>, bool) {
    if !new_song {
        return (owed, false);
    }
    if defer {
        (signed_in.then_some(rating_generation), false)
    } else {
        (None, true)
    }
}

impl App {
    /// Shows `track` as the one playing everywhere it appears, firing all requests immediately.
    pub(super) fn present(self: &Rc<Self>, track: &Track, position: f64) {
        let _ = self.present_with(track, position, false, true);
    }

    /// `present`, but a paused load doesn't flash as playing.
    pub(super) fn present_as(self: &Rc<Self>, track: &Track, position: f64, playing: bool) {
        let _ = self.present_with(track, position, false, playing);
    }

    /// Shows `track` immediately, holding back non-essential network requests until sound starts.
    pub(super) fn present_deferred(self: &Rc<Self>, track: &Track, position: f64) -> DeferredStart {
        self.present_with(track, position, true, true)
    }

    fn present_with(
        self: &Rc<Self>,
        track: &Track,
        position: f64,
        defer: bool,
        playing: bool,
    ) -> DeferredStart {
        let story_soundtrack = self.is_playing_story_soundtrack();
        let ui = self.ui();
        // Not a song shown again, as on repeat or a retry.
        let new_song = ui.global::<ApiGlobal>().get_playing_id() != track.id.as_str();
        {
            let state = &mut *self.state.borrow_mut();
            state.playback.reach(state.queue.current_uid());
        }
        self.show_track_details(&ui, track, position);
        self.np_buffered.set(0.0);
        ui.set_np_buffered(0.0);
        let had_media = self.media.borrow().is_some();
        self.show_playing(playing);
        ui.set_np_art(images::cached_or_empty(track.thumb.as_deref(), images::ROW));
        let cached_clip = if story_soundtrack {
            None
        } else {
            self.cached_motion_clip(&ui, track)
        };
        let cover_deferred = self.load_player_art_inner(track, defer, Some(cached_clip.is_some()));

        if had_media {
            self.show_media_track(track);
        }
        self.refresh_queue();
        if !defer && !story_soundtrack {
            self.persist_soon();
        }
        if defer {
            self.show_loading(true);
        }
        self.update_presence();
        if !story_soundtrack {
            self.prepare_sponsorblock(track, new_song);
            if new_song {
                self.announce_song();
            }
        }

        let mut deferred = DeferredStart {
            generation: 0,
            track_id: track.id.clone(),
            radio: None,
            cover: cover_deferred,
            replays: false,
            motion: false,
            lyrics: false,
            sponsor: false,
        };

        if story_soundtrack {
            if new_song {
                self.set_loop(-1.0, -1.0);
                self.close_lyrics_search();
                self.leave_lyrics();
                self.leave_related();
                self.forget_replays();
                self.stop_motion();
            }
            self.sync_mini();
            return deferred;
        }

        // A retry or reopen of the same song keeps its clip going.
        if new_song {
            // Even when metered, as the user asked for the block. Not a video,
            // whose song found AI would skip it mid-start.
            if !track.video {
                self.check_ai_label(track, true);
            }
            self.set_loop(-1.0, -1.0);
            self.close_lyrics_search();
            self.leave_lyrics();
            self.leave_related();
            self.forget_replays();
            if defer {
                self.reset_rating();
                if cached_clip.is_some() {
                    // Disk-cached clips cost no network and cover the static art straight away.
                    self.refresh_motion_with(cached_clip);
                } else {
                    self.stop_motion();
                    deferred.motion = true;
                }
            } else {
                self.refresh_motion_with(cached_clip);
            }
        }
        // A same-song retry keeps what is owed, so a stop before first sound doesn't lose it.
        let load_rating_now = {
            let mut state = self.state.borrow_mut();
            let (owed, load_now) = next_owed_rating(
                state.owed_rating,
                new_song,
                defer,
                state.signed_in,
                state.rating_generation,
            );
            state.owed_rating = owed;
            load_now
        };
        if load_rating_now {
            self.load_rating(track.id.clone());
        }
        if defer {
            let (replays_cached, lyrics_cached) = {
                let state = self.state.borrow();
                (
                    state.replay_curves.has_cached(&track.id),
                    state.lyrics.has_cached(&track.id),
                )
            };
            if replays_cached {
                self.load_replays();
            } else if !track.is_local() && !track.upload {
                deferred.replays = true;
            }
            if lyrics_cached {
                self.load_lyrics();
            } else {
                if self.lyrics_visible(&ui) {
                    ui.set_lyrics_loading(true);
                }
                deferred.lyrics = true;
            }
            deferred.sponsor = true;
        } else {
            self.load_replays();
            self.load_lyrics();
            self.load_related();
            self.load_sponsorblock();
        }
        // The same song again keeps its lyrics and chapters; light what it starts at.
        self.show_lyric_line(position);
        self.update_active_chapter(position);
        self.sync_mini();
        deferred
    }

    // Pushes track info right away and loads the SMTC thumbnail off the UI thread.
    pub(super) fn show_media_track(&self, track: &Track) {
        if self.media.borrow().is_none() {
            return;
        }
        let new_track = self.media_track_id.borrow().as_deref() != Some(track.id.as_str());
        if new_track {
            *self.media_track_id.borrow_mut() = Some(track.id.clone());
            *self.media_thumb_tier.borrow_mut() = None;
            let generation = self.media_thumb_gen.get().wrapping_add(1);
            self.media_thumb_gen.set(generation);
        }
        let duration = {
            let state = self.state.borrow();
            let secs = track.seconds();
            if secs > 0.0 {
                secs
            } else if state.queue.current().is_some_and(|c| c.id == track.id) {
                state.playback.duration.max(0.0)
            } else {
                0.0
            }
        };
        let speed = self.effective_speed();
        if let Some(media) = self.media.borrow_mut().as_mut() {
            media.set_track(
                &track.title,
                &track.artist_names(),
                track.album_name(),
                new_track,
                duration / speed,
            );
            schedule_media_flush(&self.media, &self.media_flush_timer);
        }
        self.load_media_thumbnail(track, 1);
    }

    // Clears SMTC metadata and sets Closed state when returning to an empty queue.
    pub(in crate::app) fn clear_media_controls(&self) {
        self.media_flush_timer.stop();
        self.media_thumb_gen
            .set(self.media_thumb_gen.get().wrapping_add(1));
        *self.media_track_id.borrow_mut() = None;
        *self.media_thumb_tier.borrow_mut() = None;
        self.reported.set(None);
        if let Some(media) = self.media.borrow_mut().as_mut() {
            media.clear();
        }
    }

    // Loads cached cover bytes on Tokio and hands the thumbnail to SMTC if still current.
    fn load_media_thumbnail(&self, track: &Track, tier: u8) {
        if self.media.borrow().is_none() {
            return;
        }
        let tier = effective_media_thumb_tier(tier, crate::platform::network::metered());
        if self
            .media_thumb_tier
            .borrow()
            .as_ref()
            .is_some_and(|(id, loaded)| id == &track.id && *loaded >= tier)
        {
            return;
        }
        let Some(url) = track.thumb.clone() else {
            return;
        };
        let generation = self.media_thumb_gen.get().wrapping_add(1);
        self.media_thumb_gen.set(generation);
        let rt = self.rt.clone();
        let media = Rc::clone(&self.media);
        let flush_timer = Rc::clone(&self.media_flush_timer);
        let thumb_gen = Rc::clone(&self.media_thumb_gen);
        let thumb_tier = Rc::clone(&self.media_thumb_tier);
        let track_id = track.id.clone();
        let _ = slint::spawn_local(async move {
            let res = rt
                .spawn_blocking(move || {
                    images::cached_bytes(&url)
                        .and_then(|bytes| crate::platform::media_controls::build_thumbnail(&bytes))
                })
                .await;
            if thumb_gen.get() == generation
                && let Ok(Some(thumb)) = res
            {
                *thumb_tier.borrow_mut() = Some((track_id, tier));
                if let Some(controls) = media.borrow_mut().as_mut() {
                    controls.set_thumbnail(Some(&thumb));
                }
                schedule_media_flush(&media, &flush_timer);
            }
        });
    }

    fn load_media_thumbnail_for_current(&self, tier: u8) {
        if self.media.borrow().is_none() {
            return;
        }
        let current = self.state.borrow().queue.current().cloned();
        if let Some(track) = current {
            self.load_media_thumbnail(&track, tier);
        }
    }

    pub(in crate::app) fn is_current(&self, id: &str) -> bool {
        self.state
            .borrow()
            .queue
            .current()
            .is_some_and(|t| t.id == id)
    }

    /// Loads `track`'s artwork and colours, unless another track is playing by then.
    pub(super) fn load_player_art(self: &Rc<Self>, track: &Track) {
        self.load_player_art_inner(track, false, None);
    }

    /// Returns true if an uncached full-player cover fetch was deferred.
    fn load_player_art_inner(
        self: &Rc<Self>,
        track: &Track,
        defer_cover: bool,
        motion_cached: Option<bool>,
    ) -> bool {
        let cover_deferred = if defer_cover {
            self.load_cached_cover(track, motion_cached)
        } else {
            self.load_cover_inner(false, motion_cached);
            false
        };
        // Without artwork, or should it fail to load, the last song's colours
        // would linger. Cached artwork sets them again at once.
        self.ui().set_np_backdrop(Image::default());
        let matched = self.matched_local_file(track);
        if matched.is_some() {
            self.keep_matched_cover(track);
        }
        let Some(url) = track.thumb.clone() else {
            if let Some(local_file) = matched {
                let id = track.id.clone();
                self.load_matched_offline_cover(
                    id.clone(),
                    local_file,
                    images::PLAYER,
                    move |app, image, accent| {
                        if !app.is_current(&id) {
                            return;
                        }
                        let ui = app.ui();
                        ui.set_np_art(image);
                        app.sync_mini();
                        if let Some(color) = accent {
                            ui.set_np_accent(color);
                            app.set_artwork_accent(images::vivid(color));
                        }
                    },
                );
            } else {
                self.set_artwork_accent(None);
            }
            return cover_deferred;
        };
        let id = track.id.clone();
        let fallback_id = id.clone();
        // While hidden/minimised, use cache-only for player art so background skips avoid network fetches.
        if self.art_hidden.get() {
            if let Some(image) = images::cached(&url, images::PLAYER) {
                let ui = self.ui();
                ui.set_np_art(image);
                self.sync_mini();
                if let Some(color) = images::accent(&url, images::PLAYER) {
                    ui.set_np_accent(color);
                    self.set_artwork_accent(images::vivid(color));
                }
                ui.set_np_backdrop(images::backdrop(&url, images::PLAYER).unwrap_or_default());
            } else if let Some(local_file) = matched {
                self.load_matched_offline_cover(
                    id.clone(),
                    local_file,
                    images::PLAYER,
                    move |app, image, accent| {
                        if !app.is_current(&id) {
                            return;
                        }
                        let ui = app.ui();
                        ui.set_np_art(image);
                        app.sync_mini();
                        if let Some(color) = accent {
                            ui.set_np_accent(color);
                            app.set_artwork_accent(images::vivid(color));
                        }
                    },
                );
            }
            return cover_deferred;
        }
        let art_cached = images::cached(&url, images::PLAYER).is_some();
        self.load_image_or(
            Some(url.clone()),
            images::PLAYER,
            |_| true,
            move |app, image| {
                if !app.is_current(&id) {
                    return;
                }
                let ui = app.ui();
                ui.set_np_art(image);
                app.sync_mini();
                if let Some(color) = images::accent(&url, images::PLAYER) {
                    ui.set_np_accent(color);
                    app.set_artwork_accent(images::vivid(color));
                }
                ui.set_np_backdrop(images::backdrop(&url, images::PLAYER).unwrap_or_default());
                if !art_cached {
                    app.load_media_thumbnail_for_current(1);
                }
            },
            move |app| {
                if let Some(local_file) = matched {
                    let check_id = fallback_id.clone();
                    app.load_matched_offline_cover(
                        fallback_id,
                        local_file,
                        images::PLAYER,
                        move |app, image, accent| {
                            if !app.is_current(&check_id) {
                                return;
                            }
                            let ui = app.ui();
                            ui.set_np_art(image);
                            app.sync_mini();
                            if let Some(color) = accent {
                                ui.set_np_accent(color);
                                app.set_artwork_accent(images::vivid(color));
                            }
                        },
                    );
                }
            },
        );
        cover_deferred
    }

    /// Probes disk once for a cached motion clip while full-player animated art is active.
    fn cached_motion_clip(&self, ui: &AppWindow, track: &Track) -> Option<PathBuf> {
        if !ui.get_full_player()
            || self.saving_power.get()
            || !self.state.borrow().settings.animated_art
        {
            return None;
        }
        self.motion.cached_clip(track)
    }

    /// True when a cached motion clip will cover the full-player static artwork straight away.
    fn motion_covers_static(&self, track: &Track) -> bool {
        !self.saving_power.get()
            && self.state.borrow().settings.animated_art
            && self.motion.cached_clip(track).is_some()
    }

    /// Shows the full-player cover if already cached; otherwise returns true so S5 defers it.
    fn load_cached_cover(&self, track: &Track, motion_cached: Option<bool>) -> bool {
        let ui = self.ui();
        ui.set_np_cover(Image::default());
        if !ui.get_full_player() || self.art_hidden.get() {
            return false;
        }
        if let Some(url) = &track.thumb
            && let Some(image) = images::cached(url, images::COVER)
        {
            ui.set_np_cover(image);
            return false;
        }
        // Skip fetching high-res still cover over the network when cached motion covers it.
        !motion_cached.unwrap_or_else(|| self.motion_covers_static(track))
    }

    /// Loads the playing track's artwork at the full player's size while it
    /// is open, and lets the last one go.
    pub(super) fn load_cover(self: &Rc<Self>) {
        self.load_cover_inner(false, None);
    }

    /// Loads the full-player static cover even when a cached motion clip exists,
    /// used as a fallback if animated decoding fails or animated art turns off.
    pub(super) fn load_static_cover_fallback(self: &Rc<Self>) {
        self.load_cover_inner(true, None);
    }

    fn load_cover_inner(self: &Rc<Self>, force_static: bool, motion_cached: Option<bool>) {
        let ui = self.ui();
        ui.set_np_cover(Image::default());
        if !ui.get_full_player() {
            return;
        }
        let Some(track) = self.state.borrow().queue.current().cloned() else {
            return;
        };
        let (id, url) = (track.id.clone(), track.thumb.clone());
        if !force_static && motion_cached.unwrap_or_else(|| self.motion_covers_static(&track)) {
            if let Some(image) = url
                .as_deref()
                .and_then(|u| images::cached(u, images::COVER))
            {
                ui.set_np_cover(image);
            }
            return;
        }
        let cover_cached = url
            .as_deref()
            .is_some_and(|u| images::cached(u, images::COVER).is_some());
        let matched = self.matched_local_file(&track);
        let fallback_id = id.clone();
        let wanted = move |app: &Rc<Self>| {
            app.ui().get_full_player() && app.is_current(&id) && !app.art_hidden.get()
        };
        let wanted_fb = wanted.clone();
        self.load_image_or(
            url,
            images::COVER,
            wanted.clone(),
            move |app, image| {
                if wanted(app) {
                    app.ui().set_np_cover(image);
                    if !cover_cached {
                        app.load_media_thumbnail_for_current(2);
                    }
                }
            },
            move |app| {
                if let Some(local_file) = matched
                    && wanted_fb(app)
                {
                    app.load_matched_offline_cover(
                        fallback_id,
                        local_file,
                        images::COVER,
                        move |app, image, _| {
                            if wanted_fb(app) {
                                app.ui().set_np_cover(image);
                            }
                        },
                    );
                }
            },
        );
    }

    pub(super) fn show_track_details(&self, ui: &AppWindow, track: &Track, position: f64) {
        ui.set_has_track(true);
        ui.set_np_title(s(&track.title));
        ui.set_np_artists(s(track.artist_names()));
        ui.set_np_has_artist(track.artist_page().is_some());
        ui.set_np_has_album(track.album_id().is_some());
        ui.set_np_podcast(track.is_episode());
        ui.set_np_duration(self.state.borrow().playback.duration as f32);
        ui.set_np_position(position as f32);
        let api = ui.global::<ApiGlobal>();
        api.set_playing_id(s(&track.id));
        api.set_playing_rating(track.rating.index());
        api.set_playing_local(track.is_local());
        api.set_playing_downloaded(self.state.borrow().downloads.contains(&track.id));
        self.sync_thumbbar();
    }

    /// Shows the stream's quality, and fills in a length the track lacked.
    pub(super) fn show_stream(&self, stream: &ResolvedStream) {
        let ui = self.ui();
        // A cached or downloaded copy drops `premium` but keeps its itag.
        ui.set_np_premium(stream.premium || crate::streams::premium::is_premium_itag(stream.itag));
        ui.set_np_quality(quality_label(stream).into());
        if let Some(duration) = stream.duration.filter(|&d| d.is_finite() && d > 0.0) {
            let mut state = self.state.borrow_mut();
            if state.playback.duration <= 0.0 {
                state.playback.duration = duration;
                let current = state.queue.current().cloned();
                drop(state);
                ui.set_np_duration(duration as f32);
                self.refresh_sponsor_bands();
                self.refresh_chapter_marks();
                if let Some(track) = current {
                    self.show_media_track(&track);
                }
                self.update_presence();
            }
        }
        self.state.borrow_mut().playback.current_premium = stream.premium;
    }

    pub(super) fn update_media_state(&self) {
        self.update_media_state_at(self.position());
    }

    fn update_media_state_at(&self, position: f64) {
        let playing = if self.ui().get_has_track() {
            Some(!self.is_paused())
        } else {
            None
        };
        let speed = self.effective_speed();
        if let Some(media) = self.media.borrow_mut().as_mut() {
            media.set_state(playing, position / speed);
        }
        self.reported.set(Some((position, Instant::now())));
    }

    /// Tells the overlay and Discord again once they've run off from the sound, as after a stall.
    pub(super) fn resync_reported(&self, position: f64) {
        if let Some((sent, at)) = self.reported.get()
            && drifted(
                sent,
                at.elapsed().as_secs_f64() * self.effective_speed(),
                position,
            )
        {
            self.report_playback_at(position);
        }
    }

    pub(super) fn update_presence(&self) {
        self.update_presence_at(self.position());
    }

    /// Tells the media overlay and Discord whether and where it is playing.
    pub(super) fn report_playback(&self) {
        self.report_playback_at(self.position());
    }

    /// Reports `position` rather than the player's, which still reports the
    /// old one until the engine has carried out a seek.
    pub(super) fn report_playback_at(&self, position: f64) {
        self.update_media_state_at(position);
        self.update_presence_at(position);
    }

    fn update_presence_at(&self, position: f64) {
        let ui = self.ui();
        let has_track = ui.get_has_track();
        let stopped = self.stopped();
        let paused = self.is_paused();
        let casting = self.is_casting();
        let cast_loading = casting && ui.get_np_loading();
        // Discord counts the time left on the clock at the active output's speed
        let speed = self.effective_speed();
        let state = self.state.borrow();
        let buffering = presence_buffering(casting, cast_loading, state.playback.started, paused);
        let (track, options) = match state.queue.current() {
            // A local file has no YouTube page to show, nor one others can see
            // an upload's; stopped or restored unplayed tracks stay quiet too.
            Some(track)
                if state.settings.discord
                    && has_track
                    && !stopped
                    && !state.is_playing_story_soundtrack()
                    && !track.is_local()
                    && !track.upload =>
            {
                let options = presence::Options {
                    buffering,
                    episode: track.is_episode(),
                    speed,
                    display: state.settings.discord_display,
                    show_paused: state.settings.discord_show_paused,
                    show_button: state.settings.discord_show_button,
                    hide_episodes: state.settings.discord_hide_episodes,
                };
                let presence = presence::Track {
                    video_id: track.id.clone(),
                    title: track.title.clone(),
                    artist: track.artist_names(),
                    album: track.album.as_ref().map(|(_, name)| name.clone()),
                    artwork_url: track.large_thumb(),
                    duration: state.playback.duration / speed,
                    position: position.min(state.playback.duration.max(0.0)) / speed,
                    paused,
                };
                (Some(presence), options)
            }
            _ => (None, presence::Options::default()),
        };
        drop(state);
        self.presence.update_with(track, options);
    }

    pub(super) fn refresh_queue(self: &Rc<Self>) {
        let (revision, current, queued_end) = {
            let state = self.state.borrow();
            (
                state.queue.revision(),
                state.queue.current_index(),
                state.queue.queued_end(),
            )
        };
        let current = current.map_or(-1, |i| i as i32);
        let ui = self.ui();
        let previous = ui.get_queue_current();
        ui.set_queue_current(current);
        ui.set_queue_queued_end(queued_end as i32);
        if self.queue_shown.replace(Some(revision)) == Some(revision) {
            if previous != current {
                for i in [previous, current] {
                    if let Ok(row) = usize::try_from(i) {
                        self.queue_model.changed(row);
                    }
                }
            }
            return;
        }
        self.forget_selection();
        self.queue_art.reset();
        self.queue_model.reset(self.state.borrow().queue.len());
    }

    /// Shows the queue entries at `rows`, whose tracks were replaced in
    /// place, without rebuilding the rest.
    pub(super) fn refresh_queue_rows(self: &Rc<Self>, rows: &[usize]) {
        let revision = self.state.borrow().queue.revision();
        if self.queue_shown.get() != Some(revision) {
            self.refresh_queue();
            return;
        }
        for &row in rows {
            self.queue_model.replaced(row);
        }
    }

    /// Loads the artwork of queue row `index`, asked for by the row once on screen.
    pub(super) fn load_queue_art(self: &Rc<Self>, index: usize) {
        let Some(url) = self
            .state
            .borrow()
            .queue
            .get(index)
            .and_then(|t| t.thumb.clone())
        else {
            return;
        };
        self.load_row_image(
            Some(url.clone()),
            index,
            |app| &app.queue_art,
            move |app| {
                app.state
                    .borrow()
                    .queue
                    .get(index)
                    .is_some_and(|track| track.thumb.as_ref() == Some(&url))
            },
            move |app, image| app.queue_model.set_art(index, image),
            |app, row| app.queue_model.release_art(row),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resends_only_once_the_overlay_runs_over_a_second_off() {
        // On time, or a little off, stays quiet.
        assert!(!drifted(10.0, 5.0, 15.0));
        assert!(!drifted(10.0, 5.0, 14.2));
        // A stall left the overlay ahead; a jump left it behind.
        assert!(drifted(10.0, 5.0, 13.5));
        assert!(drifted(10.0, 5.0, 16.5));
        // Straight after a report the player may not have caught up yet.
        assert!(!drifted(60.0, 0.5, 10.0));
    }

    #[test]
    fn labels_premium_formats_with_their_nominal_bitrate() {
        let stream = |itag, kbps| ResolvedStream {
            codec: "Opus".into(),
            bitrate_kbps: kbps,
            premium: itag == 774,
            itag,
            ..Default::default()
        };
        assert_eq!(quality_label(&stream(774, 284.6)), "OPUS 256");
        assert_eq!(quality_label(&stream(251, 146.4)), "OPUS 146");
        // A file, as a song's own FLAC plays.
        let file = ResolvedStream {
            codec: "flac".into(),
            ..Default::default()
        };
        assert_eq!(quality_label(&file), "FLAC");
    }

    #[test]
    fn owed_rating_tracks_new_songs_and_survives_same_song_retries() {
        // deferred new song while signed in records the bumped generation
        assert_eq!(
            next_owed_rating(None, true, true, true, 4),
            (Some(4), false)
        );
        assert_eq!(
            next_owed_rating(Some(1), true, true, true, 4),
            (Some(4), false)
        );
        // signed-out new song drops any stale owed rating
        assert_eq!(
            next_owed_rating(Some(2), true, true, false, 5),
            (None, false)
        );
        // non-deferred new song clears owed_rating and loads straight away
        assert_eq!(
            next_owed_rating(Some(3), true, false, true, 3),
            (None, true)
        );
        assert_eq!(
            next_owed_rating(Some(3), true, false, false, 3),
            (None, true)
        );
        // same-song retry keeps owed_rating intact, even if rate() bumped the generation
        assert_eq!(
            next_owed_rating(Some(4), false, true, true, 4),
            (Some(4), false)
        );
        assert_eq!(
            next_owed_rating(Some(4), false, true, true, 5),
            (Some(4), false)
        );
        assert_eq!(next_owed_rating(None, false, true, true, 6), (None, false));
        assert_eq!(
            next_owed_rating(Some(4), false, false, true, 4),
            (Some(4), false)
        );
        assert_eq!(next_owed_rating(None, false, false, true, 4), (None, false));
    }

    #[test]
    fn presence_buffering_tracks_local_start_and_cast_loading() {
        // local playback buffers only before first sound while unpaused
        assert!(presence_buffering(false, false, false, false));
        assert!(!presence_buffering(false, false, true, false));
        assert!(!presence_buffering(false, true, true, false));
        assert!(!presence_buffering(false, false, false, true));

        // Cast playback also buffers mid-song whenever the receiver reports loading
        assert!(presence_buffering(true, true, false, false));
        assert!(presence_buffering(true, true, true, false));
        assert!(presence_buffering(true, false, false, false));
        assert!(!presence_buffering(true, false, true, false));
        assert!(!presence_buffering(true, true, true, true));
        assert!(!presence_buffering(true, true, false, true));
    }

    #[test]
    fn metered_caps_media_thumbnail_tier_to_player_art() {
        assert_eq!(effective_media_thumb_tier(1, false), 1);
        assert_eq!(effective_media_thumb_tier(2, false), 2);
        assert_eq!(effective_media_thumb_tier(1, true), 1);
        assert_eq!(effective_media_thumb_tier(2, true), 1);
    }
}
