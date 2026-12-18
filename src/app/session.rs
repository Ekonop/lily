use std::{
    rc::Rc,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use super::{App, State, TICK, library::playlist_edit::songs, undo::Edit};
use crate::{
    api::{Page, Track, Watched, Watchtime},
    i18n::tr,
    settings::{self, Episodes},
};

/// How long after the last change the session and history are written.
/// Skipping through songs then costs one write, after the sound starts.
const PERSIST_AFTER: Duration = Duration::from_secs(2);
/// Sub-second skip watch-time pings are dropped when moving on to another track.
const MIN_SKIP_WATCH_SECS: f64 = 1.0;

/// The song playing, and how much of it has been heard.
#[derive(Default)]
pub(super) struct Listening {
    /// The song's ID until the play counts; none while history is paused.
    unheard: Option<String>,
    /// The song Replay counted the play for, and when, which extra time heard joins.
    replay: Option<(String, time::OffsetDateTime)>,
    /// The setting as the play started: heard this long, or half a shorter
    /// song, the play reaches Listen again.
    counts_after: Duration,
    heard: Duration,
    /// The position at the last tick, and when that was, so only time
    /// played through counts, not stalls or seeks.
    last_tick: Option<(f64, Instant)>,
    /// Set while the play is reported to YouTube.
    watch: Option<Watch>,
}

/// What a tick updates, borrowed apart so tests need no `State`.
struct ListenTarget<'a> {
    track: Option<&'a Track>,
    duration: f64,
    history_paused: bool,
    history: &'a mut settings::History,
    replay: &'a mut settings::Plays,
}

impl Listening {
    pub(super) fn heard(&self) -> Duration {
        self.heard
    }

    /// Replay was cleared, so the time heard since joins no play.
    pub(super) fn forget_replay(&mut self) {
        self.replay = None;
    }

    /// Returns the time heard, the song's length, whether Replay waits on a
    /// save, and whether a new minute was reached.
    fn record_at(
        &mut self,
        target: ListenTarget<'_>,
        position: f64,
        speed: f64,
        now: Instant,
        wall_now: impl FnOnce() -> time::OffsetDateTime,
    ) -> (Duration, Duration, bool, bool) {
        let length = Duration::from_secs_f64(target.duration.max(0.0));
        let before = self.heard.as_secs() / 60;
        if let Some((last, at)) = self.last_tick.replace((position, now)) {
            let moved = played_through(position - last, now.saturating_duration_since(at), speed);
            self.heard += moved;
            if let Some(watch) = self.watch.as_mut().filter(|_| !moved.is_zero()) {
                add_stretch(&mut watch.segments, last, position);
                watch.position = position;
            }
            if let Some((id, when)) = &self.replay
                && !moved.is_zero()
                && !target.history_paused
            {
                target.replay.heard_at(id, moved, *when);
            }
        }
        let heard = self.heard;
        let counts = play_counts(heard, length, self.counts_after);
        if let Some(id) = self.unheard.take_if(|_| counts) {
            target.history.mark_heard(&id);
            if !target.history_paused
                && let Some(track) = target.track.filter(|t| t.id == id)
            {
                let when = wall_now();
                target.replay.count_at(track, heard, when);
                self.replay = Some((id, when));
            }
        }
        (
            heard,
            length,
            !target.replay.is_empty(),
            heard.as_secs() / 60 != before,
        )
    }
}

/// A play's watch-time pings.
pub(super) struct Watch {
    /// Signing in or out since stops them.
    account: u64,
    /// Also tells this play from a replay of the same song.
    started: Instant,
    /// Where they go, once the play's report is answered.
    ping: Option<Watchtime>,
    sent: usize,
    /// Elapsed time since `started` when the last ping went out.
    last_sent: Duration,
    /// Stretches heard since the last ping, in song seconds.
    segments: Vec<(f64, f64)>,
    /// The end of the last stretch heard.
    position: f64,
}

/// A play taken off History while its toast offers Undo.
pub(super) struct Removal {
    /// With YouTube's token as `set_video_id`, unless the page was this PC's
    /// history.
    pub(super) track: Track,
    /// Its row on the page it was taken from.
    row: usize,
    /// The row that followed it, which it goes back before, as rows above may
    /// have gone since.
    next: Option<String>,
    /// The song as this PC's history had it, and where.
    local: Option<(Track, usize)>,
    /// The History visit it was taken from, which alone gets the row back.
    page: u64,
    account: u64,
}

/// Puts `track` back among `rows` before the row `next`, else at `row`;
/// not should they hold it already, as a fresh copy would.
fn put_back_row(rows: &mut Vec<Track>, track: Track, next: Option<&str>, row: usize) {
    if rows.iter().any(|t| t.set_video_id == track.set_video_id) {
        return;
    }
    let next =
        next.and_then(|next| (rows.iter()).position(|t| t.set_video_id.as_deref() == Some(next)));
    let at = next.unwrap_or(row.min(rows.len()));
    rows.insert(at, track);
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Flush {
    /// On the web player's schedule.
    Due,
    /// On pausing.
    Now,
    /// The play ended.
    Last,
}

/// Total seconds heard across unsent stretches.
fn watched_secs(segments: &[(f64, f64)]) -> f64 {
    segments.iter().map(|&(a, b)| (b - a).max(0.0)).sum()
}

/// Whether a watch-time ping goes out for `flush`; empty stretches and sub-1 s skips send none.
fn watchtime_due(
    flush: Flush,
    heard: bool,
    sent: usize,
    watched: f64,
    elapsed: Duration,
    next_at: Duration,
) -> bool {
    match flush {
        Flush::Due => heard && elapsed >= next_at,
        Flush::Now => heard,
        Flush::Last => heard && (sent > 0 || watched >= MIN_SKIP_WATCH_SECS),
    }
}

/// Adds a stretch played through, joining the last one it carries on from.
fn add_stretch(segments: &mut Vec<(f64, f64)>, from: f64, to: f64) {
    match segments.last_mut() {
        // `from` is the last tick's position, the very float that ended it.
        Some(last) if last.1 == from => last.1 = to,
        _ => segments.push((from, to)),
    }
}

/// What a tick adds to the time heard: forward movement no greater than the
/// song time elapsed at `speed`, so a seek adds nothing while a tick held up
/// by the UI thread loses nothing, as the sound plays on its own thread.
fn played_through(moved: f64, elapsed: Duration, speed: f64) -> Duration {
    if moved > 0.0 && moved <= (elapsed + TICK).as_secs_f64() * speed {
        Duration::from_secs_f64(moved)
    } else {
        Duration::ZERO
    }
}

/// After `after`, or half a shorter song; one of unknown length takes all of `after`.
fn play_counts(heard: Duration, length: Duration, after: Duration) -> bool {
    let needed = match length {
        Duration::ZERO => after,
        length => after.min(length / 2),
    };
    heard >= needed
}

impl App {
    /// Run as the track's sound starts: the one place a play is recorded.
    pub(super) fn record_play(self: &Rc<Self>) {
        if self.is_playing_story_soundtrack() {
            return;
        }
        // Gapless, repeat and restarting start a play without stopping.
        self.report_watchtime(Flush::Last);
        let offline = crate::platform::network::offline();
        let reported = {
            let mut state = self.state.borrow_mut();
            let reports = state.reports_plays();
            let State {
                history,
                history_plays,
                played,
                queue,
                playback,
                account,
                settings,
                ..
            } = &mut *state;
            let Some(track) = queue.current() else {
                return;
            };
            let kept = !settings.history_paused;
            if kept {
                history.record(track);
            }
            *history_plays = history_plays.wrapping_add(1);
            played.record(&track.id);
            // As YouTube Music does, so the account's recommendations and
            // Listen again follow what plays here too.
            let reported = reports && !offline && !track.is_local();
            let watch = reported.then(|| Watch {
                account: *account,
                started: Instant::now(),
                ping: None,
                sent: 0,
                last_sent: Duration::ZERO,
                segments: Vec::new(),
                position: 0.0,
            });
            let reported = watch.as_ref().map(|w| (track.id.clone(), w.started));
            playback.listening = Listening {
                unheard: kept.then(|| track.id.clone()),
                counts_after: Duration::from_secs(settings.play_counts_after.into()),
                watch,
                ..Listening::default()
            };
            reported
        };
        self.persist_soon();
        self.scrobble_started();
        if let Some((id, started)) = reported {
            self.report_play(id, started);
        }
    }

    /// Counts what was heard since the last tick, spawning nothing, so exit can use it too.
    pub(super) fn record_listened(&self, position: f64) -> (Duration, Duration, bool, bool) {
        let speed = self.effective_speed();
        let mut state = self.state.borrow_mut();
        let State {
            playback,
            settings,
            history,
            queue,
            replay,
            ..
        } = &mut *state;
        let duration = playback.duration;
        playback.listening.record_at(
            ListenTarget {
                track: queue.current(),
                duration,
                history_paused: settings.history_paused,
                history,
                replay,
            },
            position,
            speed,
            Instant::now(),
            super::local_now,
        )
    }

    /// Counts what was heard since the last tick, letting the play into
    /// Listen again and Replay once it counts; saved with the next play or
    /// on exit, Replay's later. Time heard with history paused leaves Replay out.
    pub(super) fn listened(self: &Rc<Self>, position: f64) {
        if self.is_playing_story_soundtrack() {
            return;
        }
        let (heard, length, unsaved, minute) = self.record_listened(position);
        if unsaved {
            self.save_replay_soon();
        }
        // Saved each minute heard, so a crash loses a minute at most.
        if self.keep_place_at(position, minute) && minute {
            self.persist_soon();
        }
        self.scrobble_heard(heard, length);
        self.report_watchtime(Flush::Due);
    }

    /// The tick may be stopped while paused, so the first after Play would
    /// otherwise count the jump as heard.
    pub(super) fn sought_while_paused(&self, position: f64) {
        let listening = &mut self.state.borrow_mut().playback.listening;
        if let Some(last) = &mut listening.last_tick {
            *last = (position, Instant::now());
        }
    }

    fn report_play(self: &Rc<Self>, id: String, started: Instant) {
        if crate::platform::network::offline() {
            return;
        }
        let api = self.api.clone();
        self.spawn(
            async move { api.report_play(&id).await },
            move |app, result| {
                let listening = &mut app.state.borrow_mut().playback.listening;
                let Some(watch) = listening.watch.as_mut().filter(|w| w.started == started) else {
                    return;
                };
                match result {
                    Ok(Some(ping)) => {
                        watch.ping = Some(ping);
                    }
                    Ok(None) => listening.watch = None,
                    Err(e) => {
                        log::warn!("could not add a play to the YouTube history: {e}");
                        listening.watch = None;
                    }
                }
            },
        );
    }

    /// Tells YouTube how much of the play was heard since the last ping, coalescing
    /// pings on battery saver, metered links, hidden windows, or disk-backed audio.
    pub(super) fn report_watchtime(self: &Rc<Self>, flush: Flush) {
        let paused = self.is_paused();
        let sending = {
            let mut state = self.state.borrow_mut();
            let reporting = state.reports_plays();
            let account = state.account;
            let from_disk = state
                .playback
                .playing
                .as_ref()
                .is_some_and(|(_, s, _)| s.file.is_some());
            let listening = &mut state.playback.listening;
            let Some(watch) = listening.watch.as_mut() else {
                return;
            };
            // An old play's URL never goes out with another account's cookie.
            if !reporting || watch.account != account {
                listening.watch = None;
                return;
            }
            let last = flush == Flush::Last;
            let elapsed = watch.started.elapsed();
            let heard = !watch.segments.is_empty();
            let watched = watched_secs(&watch.segments);
            let pending = match &watch.ping {
                Some(ping) => {
                    // shortcut: quitting loses up to 120 s coalesced; flush on exit if counts must be exact.
                    let due_by =
                        |coalesces| ping.due_coalesced(watch.sent, watch.last_sent, coalesces);
                    // Runs every tick, so Windows is asked only once either deadline passed.
                    let next_at = if flush == Flush::Due
                        && heard
                        && elapsed >= due_by(false).min(due_by(true))
                    {
                        let coalesces = from_disk
                            || self.saving_power.get()
                            || !self.ui_visible()
                            || crate::platform::network::metered();
                        due_by(coalesces)
                    } else {
                        Duration::MAX
                    };
                    // Offline, stretches wait for the next ping, and a final one is dropped.
                    if watchtime_due(flush, heard, watch.sent, watched, elapsed, next_at)
                        && !crate::platform::network::offline()
                    {
                        let watched = Watched {
                            segments: std::mem::take(&mut watch.segments),
                            position: watch.position,
                            elapsed,
                            paused,
                            last,
                        };
                        watch.sent += 1;
                        watch.last_sent = elapsed;
                        // What it reports, without the URL's tokens.
                        log::debug!(
                            "watch time {} at {:.0} s: heard {:?}, at {:.1} s{}{}",
                            watch.sent,
                            elapsed.as_secs_f64(),
                            watched.segments,
                            watched.position,
                            if paused { ", paused" } else { "" },
                            if last { ", final" } else { "" }
                        );
                        Some((ping.url(&watched), ping.login()))
                    } else {
                        None
                    }
                }
                None => None,
            };
            if last {
                listening.watch = None;
            }
            pending
        };
        let Some((url, expected_login)) = sending else {
            return;
        };
        let api = self.api.clone();
        self.spawn(
            async move { api.report_watchtime(url, expected_login).await },
            |_, result| {
                if let Err(e) = result {
                    log::debug!("could not report the watch time: {e}");
                }
            },
        );
    }

    pub(super) fn history_page(&self) -> Option<Page> {
        let tracks = self.state.borrow().history.tracks().cloned().collect();
        super::browse::page::track_list_page(tr!("Recently played"), tr!("History"), tracks)
    }

    /// This PC's History, or the message in its place.
    pub(super) fn show_local_history(self: &Rc<Self>) {
        self.show_or_empty(
            self.history_page(),
            tr!("Songs you play will show up here."),
        );
    }

    /// Takes the play at `index` off History at once, from this PC's history
    /// too; YouTube's, which has no undo, is told once the toast's Undo goes.
    pub(super) fn remove_from_history(self: &Rc<Self>, index: usize, track: Track) {
        // Rows still shown while History loads are the last page's.
        let loading = self.ui().get_page_loading();
        let (page, online, next, local, account) = {
            let mut state = self.state.borrow_mut();
            let Some((page, online)) = state.history_shown.filter(|_| !loading) else {
                return;
            };
            let mut next = None;
            if online {
                if track.set_video_id.is_none() {
                    drop(state);
                    return self.toast(tr!("YouTube offers no way to remove this play"));
                }
                let Some(rows) = songs(Rc::make_mut(&mut state.page))
                    .filter(|rows| rows.get(index) == Some(&track))
                else {
                    return;
                };
                rows.remove(index);
                next = rows.get(index).and_then(|t| t.set_video_id.clone());
            }
            let local = state.history.remove(&track.id);
            (page, online, next, local, state.account)
        };
        if !online && local.is_none() {
            return;
        }
        self.show_history(online);
        self.offer_undo(
            tr!("Removed from history").into(),
            Edit::History(Box::new(Removal {
                track,
                row: index,
                next,
                local,
                page,
                account,
            })),
        );
        self.persist_soon();
    }

    /// The History page on screen again, as it is now.
    fn show_history(self: &Rc<Self>, online: bool) {
        self.prepare_reshow();
        if online {
            let page = Rc::clone(&self.state.borrow().page);
            self.show_page(page);
        } else {
            self.show_local_history();
        }
    }

    /// Undone, or refused by YouTube: back in this PC's history, and on the
    /// page it was taken from should that still show.
    pub(super) fn put_back_play(self: &Rc<Self>, removal: Removal) {
        let Removal {
            track,
            row,
            next,
            local,
            page,
            account,
        } = removal;
        let online = track.set_video_id.is_some();
        let shown = {
            let mut state = self.state.borrow_mut();
            if let Some((track, at)) = local {
                state.history.put_back(track, at);
            }
            let shown = state.history_shown == Some((page, online)) && state.account == account;
            if shown
                && online
                && let Some(rows) = songs(Rc::make_mut(&mut state.page))
            {
                put_back_row(rows, track, next.as_deref(), row);
            }
            shown
        };
        self.persist_soon();
        if shown {
            self.show_history(online);
        }
    }

    /// Flushes the real queue session right away before Replay's soundtrack takes over.
    pub(super) fn save_session_now(self: &Rc<Self>) {
        self.persist_timer.stop();
        self.keep_place();
        if let Some(session) = self.session() {
            self.rt.spawn_blocking(move || session.save());
        }
    }

    pub(super) fn persist_soon(self: &Rc<Self>) {
        self.after(&self.persist_timer, PERSIST_AFTER, |app| {
            app.persist_in_background()
        });
    }

    /// The UI thread only takes copies, so a scroll never waits on the disk.
    fn persist_in_background(self: &Rc<Self>) {
        let session = self.session();
        self.keep_place();
        let (history, picks, episodes, versions) = {
            let mut state = self.state.borrow_mut();
            let picks = state.lyrics.picks.unsaved();
            let versions = state.versions_dirty.then(|| {
                state.versions_dirty = false;
                state.versions.clone()
            });
            (
                state.history.unsaved(),
                picks,
                state.episodes.unsaved(),
                versions,
            )
        };
        let history_ticket = settings::HISTORY_SAVES.ticket();
        let picks_ticket = settings::LYRICS_PICKS_SAVES.ticket();
        let episodes_ticket = settings::EPISODES_SAVES.ticket();
        let versions_ticket = settings::VERSIONS_SAVES.ticket();
        let api = self.api.clone();
        let save = self.rt.spawn_blocking(move || {
            // DPAPI and disk writes block, so off the two async workers.
            api.save_session();
            if let Some(session) = session {
                session.save();
            }
            let history = history
                .and_then(|(history, revision)| history.save(history_ticket).then_some(revision));
            let picks =
                picks.and_then(|(picks, revision)| picks.save(picks_ticket).then_some(revision));
            let episodes = episodes.and_then(|(episodes, revision)| {
                episodes.save(episodes_ticket).then_some(revision)
            });
            let versions_ok = versions.is_none_or(|v| v.save(versions_ticket));
            ((history, picks), episodes, versions_ok)
        });
        self.spawn(save, |app, saved| {
            let Ok(((history, picks), episodes, versions_ok)) = saved else {
                return;
            };
            let mut state = app.state.borrow_mut();
            if let Some(revision) = history {
                state.history.saved_up_to(revision);
            }
            if let Some(revision) = picks {
                state.lyrics.picks.saved_up_to(revision);
            }
            if let Some(revision) = episodes {
                state.episodes.saved_up_to(revision);
            }
            if !versions_ok {
                state.versions_dirty = true;
            }
        });
    }

    /// On exit, stopping the sound once its place is read; the recent
    /// searches are saved again in case an earlier save failed.
    pub(super) fn persist(&self) {
        self.persist_timer.stop();
        // The time since the last tick, before the sound stops and Replay saves.
        if !self.is_playing_story_soundtrack() && self.is_playing_active() {
            let _ = self.record_listened(self.position());
        }
        let session = self.session();
        self.keep_place();
        self.player.stop();
        if let Some(session) = session {
            session.save();
        }
        let mut state = self.state.borrow_mut();
        if let Some((history, revision)) = state.history.unsaved()
            && history.save(settings::HISTORY_SAVES.ticket())
        {
            state.history.saved_up_to(revision);
        }
        if let Some((picks, revision)) = state.lyrics.picks.unsaved()
            && picks.save(settings::LYRICS_PICKS_SAVES.ticket())
        {
            state.lyrics.picks.saved_up_to(revision);
        }
        if let Some((episodes, revision)) = state.episodes.unsaved()
            && episodes.save(settings::EPISODES_SAVES.ticket())
        {
            state.episodes.saved_up_to(revision);
        }
        if state.versions_dirty && state.versions.save(settings::VERSIONS_SAVES.ticket()) {
            state.versions_dirty = false;
        }
        state.searches.save();
        state.scrobbler.save();
        let volume_changed =
            self.saved_volume.get() != (state.settings.volume, state.settings.muted);
        let pending_settings =
            self.settings_saved_ticket.load(Ordering::Acquire) < self.settings_pending_ticket.get();
        let ticket = settings::SETTINGS_SAVES.ticket();
        if (self.settings_dirty.get() || volume_changed || pending_settings)
            && state.settings.save_ticket(ticket)
        {
            self.settings_dirty.set(false);
            self.saved_volume
                .set((state.settings.volume, state.settings.muted));
            self.settings_pending_ticket.set(ticket);
            self.settings_saved_ticket
                .fetch_max(ticket, Ordering::Release);
        }
        drop(state);
        self.flush_downloads_now();
        self.save_replay_now();
        self.save_song_versions_now();
        self.save_segments_now();
        self.api.save_session();
        // Flush Automix last so any final audio-thread write finishes after `player.stop()`.
        self.save_automix_now();
    }

    /// Marks the playing episode finished, or forgets a long track's place,
    /// when playback reaches its natural end.
    pub(super) fn mark_ended(self: &Rc<Self>) {
        if self.is_playing_story_soundtrack() {
            return;
        }
        let changed = {
            let state = &mut *self.state.borrow_mut();
            let duration = state.playback.duration;
            let Some(track) = (state.queue.current()).filter(|t| Episodes::keeps(t, duration))
            else {
                return;
            };
            let length = duration.max(track.seconds());
            if length > 0.0 {
                (state.episodes).leave(&track.id, length, length, track.is_episode())
            } else {
                state.episodes.set_listened(&track.id, true)
            }
        };
        if changed {
            self.persist_soon();
        }
    }

    /// Marks episode `id` listened or unlistened.
    pub(in crate::app) fn set_episode_listened(self: &Rc<Self>, id: &str, listened: bool) {
        let changed = self.state.borrow_mut().episodes.set_listened(id, listened);
        if changed {
            self.persist_soon();
        }
    }

    /// Keeps where the episode or long track got to on a tick, throttled to 1 Hz
    /// (whole-second changes) unless `force` is set (e.g. minute boundary).
    fn keep_place_at(&self, position: f64, force: bool) -> bool {
        let state = &mut *self.state.borrow_mut();
        if state.is_playing_story_soundtrack() {
            return false;
        }
        let playback = &state.playback;
        let Some(track) = (state.queue.current()).filter(|t| Episodes::keeps(t, playback.duration))
        else {
            return false;
        };
        let stamp = (playback.generation, position.max(0.0) as u64);
        if !force && self.last_place_sec.get() == Some(stamp) {
            return false;
        }
        self.last_place_sec.set(Some(stamp));
        let length = playback.duration;
        (state.episodes).leave(&track.id, position, length, track.is_episode())
    }

    /// Keeps, in memory, where the episode or long track got to once it
    /// sounded or knows its start; returns whether that moved.
    pub(super) fn keep_place(&self) -> bool {
        let cast_pos = self.is_casting().then(|| self.cast_position());
        let state = &mut *self.state.borrow_mut();
        if state.is_playing_story_soundtrack() {
            return false;
        }
        let playback = &state.playback;
        let Some(track) = (state.queue.current()).filter(|t| Episodes::keeps(t, playback.duration))
        else {
            return false;
        };
        // As `position` reads it, only once known to keep a place.
        let position = if let Some(pos) = cast_pos {
            pos
        } else {
            match &playback.resume {
                _ if playback.started => self.player.position(),
                Some((id, position)) if *id == track.id => *position,
                _ => return false,
            }
        };
        self.last_place_sec
            .set(Some((playback.generation, position.max(0.0) as u64)));
        let length = playback.duration;
        (state.episodes).leave(&track.id, position, length, track.is_episode())
    }

    pub(super) fn resume_position(&self) -> f64 {
        let state = self.state.borrow();
        let current = state.queue.current().map(|t| t.id.as_str());
        match &state.playback.resume {
            Some((id, position)) if Some(id.as_str()) == current => *position,
            _ => 0.0,
        }
    }

    /// Where the current song is: the Cast's clock, the player's place once it
    /// sounds, else where it is to start, as the player holds nothing of it yet.
    pub(super) fn position(&self) -> f64 {
        if self.is_casting() {
            self.cast_position()
        } else if self.state.borrow().playback.started {
            self.player.position()
        } else {
            self.resume_position()
        }
    }

    fn session(&self) -> Option<settings::SessionSave> {
        let state = self.state.borrow();
        if state.is_playing_story_soundtrack() {
            return None;
        }
        self.session_cache.borrow_mut().capture(
            &state.queue,
            self.position(),
            state.playback.duration,
        )
    }

    pub(super) fn restore_session(self: &Rc<Self>) {
        let Some(mut session) = settings::Session::load() else {
            return;
        };
        let tracks = std::mem::take(&mut session.queue);
        let saved_len = tracks.len();
        let track = tracks[session.index].clone();
        let position = {
            let mut state = self.state.borrow_mut();
            // An episode's or long track's place may have been kept since, as by a pause.
            let position = if Episodes::keeps(&track, session.duration) {
                state.episodes.place(&track.id).unwrap_or(0.0)
            } else {
                session.position
            };
            state.set_queue(tracks, session.index, false);
            state
                .queue
                .mark_recommended(session.recommended.iter().copied());
            state.queue.mark_queued(session.queued.iter().copied());
            state.playback.resume = Some((track.id.clone(), position));
            state.playback.duration = track.duration.map_or(session.duration, f64::from);
            self.session_cache
                .borrow_mut()
                .adopt(&state.queue, &session, saved_len, position);
            position
        };
        self.apply_speed();
        self.show_track_details(&self.ui(), &track, position);
        self.show_playing(false);
        self.load_player_art(&track);
        self.refresh_queue();
    }

    /// Plays the restored track from where it was, should Settings ask.
    pub fn resume_on_open(self: &Rc<Self>) {
        if self.state.borrow().settings.resume_on_open && self.stopped() {
            self.toggle_play();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_removal_goes_back_before_the_row_that_followed_it() {
        let row = |token: &str| Track {
            set_video_id: Some(token.into()),
            ..Default::default()
        };
        let order = |rows: &[Track]| {
            (rows.iter())
                .map(|t| t.set_video_id.clone().unwrap())
                .collect::<Vec<_>>()
        };
        // "c" was taken from row 2 before "d", then "a" from above it.
        let mut rows = vec![row("b"), row("d")];
        put_back_row(&mut rows, row("c"), Some("d"), 2);
        assert_eq!(order(&rows), ["b", "c", "d"]);
        put_back_row(&mut rows, row("e"), None, 9);
        assert_eq!(order(&rows), ["b", "c", "d", "e"], "last, as it was");
        put_back_row(&mut rows, row("a"), Some("gone"), 0);
        assert_eq!(order(&rows), ["a", "b", "c", "d", "e"], "where it was");
        put_back_row(&mut rows, row("c"), Some("d"), 2);
        assert_eq!(rows.len(), 5, "a fresh copy holding it");
    }

    #[test]
    fn counts_only_time_played_through() {
        let ms = Duration::from_millis;
        assert_eq!(played_through(0.25, ms(250), 1.0), ms(250), "a tick");
        assert_eq!(
            played_through(5.0, ms(5000), 1.0),
            ms(5000),
            "a tick held up by the UI thread"
        );
        assert_eq!(played_through(30.0, ms(250), 1.0), Duration::ZERO, "a seek");
        assert_eq!(played_through(-30.0, ms(250), 1.0), Duration::ZERO, "back");
        assert_eq!(played_through(0.0, ms(250), 1.0), Duration::ZERO, "paused");
        assert_eq!(
            played_through(0.5, ms(250), 2.0),
            ms(500),
            "a tick at twice the speed"
        );
    }

    #[test]
    fn a_play_counts_after_its_delay_or_half_a_short_song() {
        let secs = Duration::from_secs;
        let counts = |heard, length| play_counts(secs(heard), secs(length), secs(30));
        assert!(!counts(1, 200), "a skip");
        assert!(!counts(29, 200));
        assert!(counts(30, 200));
        assert!(counts(10, 20), "half a short song");
        assert!(!counts(0, 0), "an unknown length");
        assert!(counts(30, 0));
        assert!(play_counts(secs(10), secs(200), secs(10)));
        assert!(!play_counts(secs(59), secs(200), secs(60)));
        assert!(
            play_counts(secs(45), secs(90), secs(60)),
            "half a song shorter than two delays"
        );
    }

    #[test]
    fn joins_stretches_played_on_and_splits_them_at_a_seek() {
        let mut segments = Vec::new();
        add_stretch(&mut segments, 0.0, 0.25);
        add_stretch(&mut segments, 0.25, 0.5);
        assert_eq!(segments, [(0.0, 0.5)], "played on");
        add_stretch(&mut segments, 60.0, 60.25);
        assert_eq!(segments, [(0.0, 0.5), (60.0, 60.25)], "after a seek");
    }

    #[test]
    fn skips_final_watchtime_ping_when_nothing_was_heard_or_sub_second_skip() {
        let secs = Duration::from_secs;
        assert!(!watchtime_due(
            Flush::Last,
            false,
            0,
            0.0,
            secs(10),
            secs(5)
        ));
        assert!(!watchtime_due(Flush::Last, true, 0, 0.75, secs(1), secs(5)));
        assert!(watchtime_due(Flush::Last, true, 0, 1.0, secs(1), secs(5)));
        // Once an earlier ping went out, even a tiny trailing stretch still flushes final.
        assert!(watchtime_due(Flush::Last, true, 1, 0.25, secs(15), secs(5)));
        assert!(!watchtime_due(Flush::Now, false, 0, 0.0, secs(10), secs(5)));
        assert!(watchtime_due(Flush::Now, true, 0, 0.25, secs(0), secs(5)));
        assert!(!watchtime_due(Flush::Due, false, 0, 0.0, secs(10), secs(5)));
        assert!(!watchtime_due(Flush::Due, true, 0, 4.0, secs(4), secs(5)));
        assert!(watchtime_due(Flush::Due, true, 0, 5.0, secs(5), secs(5)));
        assert_eq!(watched_secs(&[(0.0, 0.5), (10.0, 10.75)]), 1.25);
    }

    fn utc(year: i32, month: u8, day: u8, hour: u8, min: u8, sec: u8) -> time::OffsetDateTime {
        time::Date::from_calendar_date(year, time::Month::try_from(month).unwrap(), day)
            .unwrap()
            .with_hms(hour, min, sec)
            .unwrap()
            .assume_utc()
    }

    #[test]
    fn record_listened_flushes_sub_tick_delta_and_pins_midnight_rollover() {
        let track = Track {
            id: "song1".into(),
            title: "Midnight Song".into(),
            ..Default::default()
        };
        let mut history = settings::History::default();
        history.record(&track);
        let mut replay = settings::Plays::default();
        let t0 = Instant::now();
        let mut listening = Listening {
            unheard: Some(track.id.clone()),
            counts_after: Duration::from_secs(30),
            heard: Duration::from_millis(29_875),
            last_tick: Some((29.875, t0)),
            watch: Some(Watch {
                account: 1,
                started: t0,
                ping: None,
                sent: 0,
                last_sent: Duration::ZERO,
                segments: Vec::new(),
                position: 0.0,
            }),
            ..Listening::default()
        };
        assert_eq!(history.heard().count(), 0);
        assert!(replay.is_empty());

        let day1 = utc(2026, 12, 31, 23, 59, 50);
        let day2 = utc(2027, 1, 1, 0, 0, 10);

        // final sub-tick delta crosses counts_after and records the play on day1
        let (heard, length, unsaved, minute) = listening.record_at(
            ListenTarget {
                track: Some(&track),
                duration: 180.0,
                history_paused: false,
                history: &mut history,
                replay: &mut replay,
            },
            30.0,
            1.0,
            t0 + Duration::from_millis(125),
            || day1,
        );
        assert_eq!(heard, Duration::from_secs(30));
        assert_eq!(length, Duration::from_secs(180));
        assert!(unsaved);
        assert!(!minute);
        assert_eq!(history.heard().count(), 1);
        assert_eq!(listening.replay, Some(("song1".into(), day1)));
        assert_eq!(listening.watch.as_ref().unwrap().segments, [(29.875, 30.0)]);

        // extra time after midnight stays pinned to day1 and never creates a day2 entry
        let (heard, _, unsaved, _) = listening.record_at(
            ListenTarget {
                track: Some(&track),
                duration: 180.0,
                history_paused: false,
                history: &mut history,
                replay: &mut replay,
            },
            30.25,
            1.0,
            t0 + Duration::from_millis(375),
            || day2,
        );
        assert_eq!(heard, Duration::from_millis(30_250));
        assert!(unsaved);
        assert_eq!(listening.replay, Some(("song1".into(), day1)));
        assert_eq!(
            listening.watch.as_ref().unwrap().segments,
            [(29.875, 30.25)]
        );
        assert_eq!(replay.on_day("song1", day1.date()), Some((1, 30_250)));
        assert_eq!(replay.on_day("song1", day2.date()), None);

        // clearing Replay drops the pin so later ticks don't re-add time without a play
        listening.forget_replay();
        let (heard, _, _, _) = listening.record_at(
            ListenTarget {
                track: Some(&track),
                duration: 180.0,
                history_paused: false,
                history: &mut history,
                replay: &mut replay,
            },
            30.5,
            1.0,
            t0 + Duration::from_millis(625),
            || day2,
        );
        assert_eq!(heard, Duration::from_millis(30_500));
        assert_eq!(replay.on_day("song1", day1.date()), Some((1, 30_250)));
    }

    #[test]
    fn record_listened_respects_paused_history_speed_and_minute_boundary() {
        let track = Track {
            id: "song2".into(),
            ..Default::default()
        };
        let mut history = settings::History::default();
        history.record(&track);
        let mut replay = settings::Plays::default();
        let t0 = Instant::now();
        let mut listening = Listening {
            unheard: Some(track.id.clone()),
            counts_after: Duration::from_secs(60),
            heard: Duration::from_millis(59_500),
            last_tick: Some((59.5, t0)),
            ..Listening::default()
        };

        // at 1x speed a 0.75 s jump in 250 ms looks like a seek and adds nothing
        let (heard, _, unsaved, minute) = listening.record_at(
            ListenTarget {
                track: Some(&track),
                duration: 200.0,
                history_paused: true,
                history: &mut history,
                replay: &mut replay,
            },
            60.25,
            1.0,
            t0 + Duration::from_millis(250),
            || utc(2026, 12, 12, 12, 0, 0),
        );
        assert_eq!(heard, Duration::from_millis(59_500));
        assert!(!unsaved);
        assert!(!minute);
        assert_eq!(history.heard().count(), 0);

        // at 2x speed the same 0.75 s advance counts and crosses the minute mark without touching Replay
        listening.last_tick = Some((59.5, t0));
        let (heard, _, unsaved, minute) = listening.record_at(
            ListenTarget {
                track: Some(&track),
                duration: 200.0,
                history_paused: true,
                history: &mut history,
                replay: &mut replay,
            },
            60.25,
            2.0,
            t0 + Duration::from_millis(250),
            || utc(2026, 12, 12, 12, 0, 0),
        );
        assert_eq!(heard, Duration::from_millis(60_250));
        assert!(!unsaved);
        assert!(minute);
        assert!(replay.is_empty());
        assert!(listening.replay.is_none());
        assert_eq!(history.heard().count(), 1);
    }
}
