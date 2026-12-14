//! Scrobbling to Last.fm and ListenBrainz: connecting the accounts, and
//! logging each song once enough of it has been heard.

use std::{
    cell::{Ref, RefMut},
    collections::VecDeque,
    rc::Rc,
    time::{Duration, Instant},
};

use slint::{SharedString, Timer};

use crate::api::Track;
use crate::app::App;
use crate::i18n::tr;
use crate::lastfm;
use crate::scrobbling::{self, Error, Pending, Play, Service, Session};

/// Polling for access allowed in the browser. The token lasts an hour, and
/// someone who first has to sign up or reset a password can take a while.
const POLL_EVERY: Duration = Duration::from_secs(3);
const POLL_FOR: Duration = Duration::from_secs(20 * 60);
const RETRY_AFTER: Duration = Duration::from_secs(60);
/// Debounce before sending `nowPlaying` so quick skips never hit scrobble services.
const NOW_PLAYING_DELAY: Duration = Duration::from_secs(4);
/// Retries of a love Last.fm failed to take, a minute apart.
const LOVE_RETRIES: u8 = 3;

/// One service's account and the plays it has yet to take.
#[derive(Default)]
struct Link {
    session: Option<Session>,
    pending: Pending,
    sending: bool,
    /// After a refused batch, this many go one by one to find the bad play.
    singles: usize,
    /// Bumped on connect and disconnect, so late replies are ignored.
    generation: u64,
}

impl Link {
    fn load(service: Service) -> Self {
        let session = service.load_session();
        let mut pending = service.pending();
        if let Some(session) = &session {
            pending.for_account(&session.name);
        }
        Self {
            session,
            pending,
            ..Default::default()
        }
    }
}

/// A Last.fm love or unlove waiting for its turn.
#[derive(Debug, PartialEq, Eq)]
struct Love {
    id: String,
    artist: String,
    track: String,
    loved: bool,
    tries: u8,
}

/// `default()` is a disconnected one that reads nothing from disk.
#[derive(Default)]
pub(in crate::app) struct Scrobbler {
    /// By `Service::ALL`'s order.
    links: [Link; 2],
    /// The song playing and the scrobble percent set when it started, until enough is heard.
    playing: Option<(Play, u32)>,
    /// Unsent `nowPlaying` update waiting on the 4 s settle timer (generation + play).
    now_playing_pending: Option<(u64, Play)>,
    /// Sent one at a time so rapid toggles land in order; in memory only, so any left at quit are lost.
    loves: VecDeque<Love>,
    loving: bool,
}

impl Scrobbler {
    pub(in crate::app) fn load() -> Self {
        Self {
            links: Service::ALL.map(Link::load),
            ..Self::default()
        }
    }

    fn take_counted_play(&mut self, heard: Duration, length: Duration) -> Option<Play> {
        self.playing
            .take_if(|(_, pct)| scrobbling::counts(heard, length, *pct))
            .map(|(play, _)| play)
    }

    /// Queues a love or unlove, or turns a queued one for the same song round.
    fn enqueue_love(&mut self, track: &Track, loved: bool, enabled: bool) -> bool {
        if !enabled || track.is_episode() || self.links[Service::LastFm as usize].session.is_none()
        {
            return false;
        }
        let artist = track.artists.first().map_or("", |a| a.name.as_str());
        if artist.is_empty() || track.title.is_empty() {
            return false;
        }
        if let Some(existing) = self.loves.iter_mut().find(|item| item.id == track.id) {
            existing.loved = loved;
        } else {
            self.loves.push_back(Love {
                id: track.id.clone(),
                artist: artist.to_owned(),
                track: track.title.clone(),
                loved,
                tries: 0,
            });
        }
        true
    }

    /// Puts a love Last.fm failed to take back first, unless toggled again since,
    /// tried enough, or its account is gone.
    fn retry_love(&mut self, mut love: Love, generation: u64) -> bool {
        if self.links[Service::LastFm as usize].generation != generation
            || love.tries >= LOVE_RETRIES
            || self.loves.iter().any(|item| item.id == love.id)
        {
            return false;
        }
        love.tries += 1;
        self.loves.push_front(love);
        true
    }

    /// The next love, marked in flight; the queue goes if Last.fm was signed out.
    fn take_next_love(&mut self) -> Option<(Session, u64, Love)> {
        if self.loving {
            return None;
        }
        let link = &self.links[Service::LastFm as usize];
        let Some(session) = link.session.as_ref() else {
            self.loves.clear();
            return None;
        };
        let generation = link.generation;
        let love = self.loves.pop_front()?;
        let session = session.clone();
        self.loving = true;
        Some((session, generation, love))
    }

    /// Forgets the service's session, true when none is left connected.
    fn end_service(&mut self, service: Service) -> bool {
        let link = &mut self.links[service as usize];
        link.generation += 1;
        link.session = None;
        link.singles = 0;
        if service == Service::LastFm {
            self.loves.clear();
        }
        !self.has_connected_service()
    }

    fn has_connected_service(&self) -> bool {
        self.links.iter().any(|link| link.session.is_some())
    }

    fn has_pending_now_playing(&self, generation: u64) -> bool {
        self.now_playing_pending
            .as_ref()
            .is_some_and(|(pending_gen, _)| *pending_gen == generation)
    }

    /// Moves an unsent `nowPlaying` onto a reopened play's generation.
    fn carry_now_playing_generation(&mut self, from: u64, to: u64) {
        if let Some((pending_gen, _)) = &mut self.now_playing_pending
            && *pending_gen == from
        {
            *pending_gen = to;
        }
    }

    /// Takes the pending `nowPlaying` update when unpaused and still on the same play generation.
    fn take_due_now_playing(&mut self, generation: u64, paused: bool) -> Option<Play> {
        if paused {
            return None;
        }
        self.now_playing_pending
            .take_if(|(pending_gen, _)| *pending_gen == generation)
            .map(|(_, play)| play)
    }

    fn cancel_now_playing(&mut self) {
        self.now_playing_pending = None;
    }

    pub(in crate::app) fn save(&mut self) {
        for link in &mut self.links {
            link.pending.save();
        }
    }
}

impl App {
    fn link(&self, service: Service) -> Ref<'_, Link> {
        Ref::map(self.state.borrow(), |state| {
            &state.scrobbler.links[service as usize]
        })
    }

    fn link_mut(&self, service: Service) -> RefMut<'_, Link> {
        RefMut::map(self.state.borrow_mut(), |state| {
            &mut state.scrobbler.links[service as usize]
        })
    }

    pub(in crate::app) fn show_scrobbling(&self) {
        self.ui().set_lastfm_available(lastfm::available());
        for service in Service::ALL {
            self.show_scrobbling_account(service);
        }
    }

    fn show_scrobbling_account(&self, service: Service) {
        let name: SharedString = self
            .link(service)
            .session
            .as_ref()
            .map_or_else(SharedString::new, |s| s.name.as_str().into());
        let ui = self.ui();
        match service {
            Service::LastFm => ui.set_lastfm_user(name),
            Service::ListenBrainz => ui.set_listenbrainz_user(name),
        }
    }

    fn show_scrobbling_connecting(&self, service: Service, connecting: bool) {
        let ui = self.ui();
        match service {
            Service::LastFm => ui.set_lastfm_connecting(connecting),
            Service::ListenBrainz => ui.set_listenbrainz_connecting(connecting),
        }
    }

    /// Starts logging the song just started, and debounces `nowPlaying` by 4 s.
    pub(in crate::app) fn scrobble_started(self: &Rc<Self>) {
        self.scrobble_now_playing_timer.stop();
        {
            let mut state = self.state.borrow_mut();
            let state = &mut *state;
            let generation = state.playback.generation;
            let percent = state.settings.scrobble_percent;
            let scrobbler = &mut state.scrobbler;
            scrobbler.playing = None;
            scrobbler.cancel_now_playing();
            if !scrobbler.has_connected_service() {
                return;
            }
            // An episode is no music to log.
            let Some(track) = state.queue.current().filter(|t| !t.is_episode()) else {
                return;
            };
            let play = Play {
                // The first artist, as Last.fm's catalogue lists features
                // in the title rather than as artists.
                artist: track
                    .artists
                    .first()
                    .map(|a| a.name.clone())
                    .unwrap_or_default(),
                track: track.title.clone(),
                album: track.album.as_ref().map(|(_, name)| name.clone()),
                duration: track.duration,
                timestamp: time::OffsetDateTime::now_utc().unix_timestamp(),
                local: track.is_local(),
            };
            // Both refuse a play without either.
            if play.artist.is_empty() || play.track.is_empty() {
                return;
            }
            scrobbler.playing = Some((play.clone(), percent));
            scrobbler.now_playing_pending = Some((generation, play));
        }
        // Always register the callback so `scrobble_paused(false)` can restart it via `&self`.
        self.after(&self.scrobble_now_playing_timer, NOW_PLAYING_DELAY, |app| {
            app.send_pending_now_playing()
        });
        if self.is_paused() {
            self.scrobble_now_playing_timer.stop();
        }
    }

    /// Holds the 4 s `nowPlaying` timer while paused or restarting, keeping the pending play.
    pub(in crate::app) fn pause_now_playing_scrobble(&self) {
        self.scrobble_now_playing_timer.stop();
    }

    /// Carries an unsent `nowPlaying` across a same-play restart or fallback retry.
    pub(in crate::app) fn carry_now_playing_generation(&self, from: u64, to: u64) {
        self.state
            .borrow_mut()
            .scrobbler
            .carry_now_playing_generation(from, to);
    }

    /// Pauses or re-arms the 4 s `nowPlaying` timer across pause and resume.
    pub(in crate::app) fn scrobble_paused(&self, paused: bool) {
        if paused {
            self.pause_now_playing_scrobble();
            return;
        }
        let rearm = {
            let state = self.state.borrow();
            state.playback.started
                && state
                    .scrobbler
                    .has_pending_now_playing(state.playback.generation)
        };
        if rearm && !self.scrobble_now_playing_timer.running() {
            self.scrobble_now_playing_timer.restart();
        }
    }

    /// Cancels any unsent `nowPlaying` update on skip, stop or disconnect.
    pub(in crate::app) fn cancel_now_playing_scrobble(&self) {
        self.scrobble_now_playing_timer.stop();
        self.state.borrow_mut().scrobbler.cancel_now_playing();
    }

    fn send_pending_now_playing(self: &Rc<Self>) {
        let paused = self.is_paused();
        let (play, sends) = {
            let mut state = self.state.borrow_mut();
            let generation = state.playback.generation;
            let scrobbler = &mut state.scrobbler;
            let Some(play) = scrobbler.take_due_now_playing(generation, paused) else {
                return;
            };
            let sends: Vec<_> = Service::ALL
                .into_iter()
                .zip(&scrobbler.links)
                .filter_map(|(service, link)| {
                    Some((service, link.session.clone()?, link.generation))
                })
                .collect();
            (play, sends)
        };
        for (service, session, generation) in sends {
            let play = play.clone();
            self.spawn(
                async move { service.now_playing(&session, &play).await },
                move |app, result| app.scrobble_answered(service, result, generation),
            );
        }
    }

    /// Logs the song once the chosen share of it or four minutes has been heard.
    pub(in crate::app) fn scrobble_heard(self: &Rc<Self>, heard: Duration, length: Duration) {
        {
            let scrobbler = &mut self.state.borrow_mut().scrobbler;
            let Some(play) = scrobbler.take_counted_play(heard, length) else {
                return;
            };
            let links = Service::ALL.into_iter().zip(&mut scrobbler.links);
            for (service, link) in links.filter(|(_, l)| l.session.is_some()) {
                link.pending.push(play.clone());
                // Saved now, so a crash before the service answers loses nothing.
                let Some(save) = link.pending.save_later() else {
                    continue;
                };
                self.spawn(self.rt.spawn_blocking(save), move |app, saved| {
                    if !matches!(saved, Ok(true)) {
                        app.link_mut(service).pending.save_failed();
                    }
                });
            }
        }
        self.send_scrobbles();
    }

    /// Loves or unloves a liked or unliked song on Last.fm.
    pub(in crate::app) fn scrobble_love(self: &Rc<Self>, track: &Track, loved: bool) {
        let queued = {
            let mut state = self.state.borrow_mut();
            let enabled = state.settings.lastfm_love;
            state.scrobbler.enqueue_love(track, loved, enabled)
        };
        if queued {
            self.send_next_love();
        }
    }

    fn send_next_love(self: &Rc<Self>) {
        let next = self.state.borrow_mut().scrobbler.take_next_love();
        let Some((session, generation, love)) = next else {
            return;
        };
        let (artist, track, loved) = (love.artist.clone(), love.track.clone(), love.loved);
        self.spawn(
            async move { lastfm::love(&session, &artist, &track, loved).await },
            move |app, result| {
                let retry = {
                    let scrobbler = &mut app.state.borrow_mut().scrobbler;
                    scrobbler.loving = false;
                    matches!(result, Err(Error::Failed(_)))
                        && scrobbler.retry_love(love, generation)
                };
                app.scrobble_answered(Service::LastFm, result, generation);
                if retry {
                    app.send_scrobbles_later();
                } else {
                    app.send_next_love();
                }
            },
        );
    }

    /// Sends every service its pending plays, and Last.fm any waiting loves.
    pub(in crate::app) fn send_scrobbles(self: &Rc<Self>) {
        for service in Service::ALL {
            self.send_scrobbles_to(service);
        }
        self.send_next_love();
    }

    /// Sends the oldest pending plays, then the rest, saving them once the
    /// service answers.
    fn send_scrobbles_to(self: &Rc<Self>, service: Service) {
        let (session, batch, generation) = {
            let mut link = self.link_mut(service);
            if link.sending || link.pending.is_empty() {
                return;
            }
            let Some(session) = link.session.clone() else {
                return;
            };
            link.sending = true;
            let batch = link.pending.batch(link.singles > 0);
            (session, batch, link.generation)
        };
        // A copy, as `work` returns only the result, which a panic still delivers.
        let sent = batch.clone();
        self.spawn(
            async move { service.scrobble(&session, &sent).await },
            move |app, result| {
                let (more, save) = {
                    let link = &mut *app.link_mut(service);
                    link.sending = false;
                    let more = match &result {
                        // An earlier account's reply; send what queued behind it.
                        _ if link.generation != generation => true,
                        Ok(()) => {
                            link.pending.sent(&batch);
                            link.singles = link.singles.saturating_sub(1);
                            true
                        }
                        // One play spoils a batch; find it, and drop it alone.
                        Err(Error::Rejected(_)) if batch.len() > 1 => {
                            link.singles = batch.len();
                            true
                        }
                        // Wait, so a refusal not about the play costs one a minute, not all.
                        Err(Error::Rejected(e)) => {
                            log::warn!("{} refused a play: {e}", service.name());
                            link.pending.sent(&batch);
                            link.singles = link.singles.saturating_sub(1);
                            false
                        }
                        Err(_) => false,
                    };
                    let more = (!link.pending.is_empty()).then_some(more);
                    // Once the drain stops; the exit save covers a crash mid-drain.
                    let save = (more != Some(true))
                        .then(|| link.pending.save_later())
                        .flatten();
                    (more, save)
                };
                if let Some(save) = save {
                    app.spawn(app.rt.spawn_blocking(save), move |app, saved| {
                        if !matches!(saved, Ok(true)) {
                            app.link_mut(service).pending.save_failed();
                        }
                    });
                }
                app.scrobble_answered(service, result, generation);
                match more {
                    Some(true) => app.send_scrobbles_to(service),
                    Some(false) => app.send_scrobbles_later(),
                    None => {}
                }
            },
        );
    }

    /// Tries the plays again in a while, as nothing else may send them until
    /// another song counts.
    fn send_scrobbles_later(self: &Rc<Self>) {
        self.after(&self.scrobble_timer, RETRY_AFTER, |app| {
            app.send_scrobbles()
        });
    }

    /// Forgets a revoked account, keeping its plays; logs other failures.
    fn scrobble_answered(
        self: &Rc<Self>,
        service: Service,
        result: Result<(), Error>,
        generation: u64,
    ) {
        match result {
            Ok(()) | Err(Error::Rejected(_)) => {}
            Err(_) if self.link(service).generation != generation => {}
            Err(Error::SignedOut) => {
                self.end_scrobbling(service);
                self.toast(tr!(
                    "{} no longer allows access. Connect it again in Settings.",
                    service.name()
                ));
            }
            Err(e) => log::warn!("{}: {e}", service.name()),
        }
    }

    /// Starts an attempt to connect, returning its generation.
    fn begin_scrobbling_connect(&self, service: Service) -> u64 {
        let generation = {
            let mut link = self.link_mut(service);
            link.generation += 1;
            link.generation
        };
        self.show_scrobbling_connecting(service, true);
        generation
    }

    /// Opens Last.fm in the browser for the user to allow access, then
    /// waits for them to.
    pub(in crate::app) fn connect_lastfm(self: &Rc<Self>) {
        let generation = self.begin_scrobbling_connect(Service::LastFm);
        self.spawn(lastfm::authorise(), move |app, result| {
            if app.link(Service::LastFm).generation != generation {
                return;
            }
            match result {
                Ok((page, token)) => {
                    crate::http::open_in_browser(&page);
                    app.poll_lastfm(token, generation, Instant::now());
                }
                Err(e) => app.scrobbling_not_connected(Service::LastFm, &e),
            }
        });
    }

    /// Asks whether access was allowed, again every few seconds until it is,
    /// through any brief failure to reach Last.fm.
    fn poll_lastfm(self: &Rc<Self>, token: String, generation: u64, since: Instant) {
        let asked = token.clone();
        self.spawn(
            async move { lastfm::session(&asked).await },
            move |app, result| {
                if app.link(Service::LastFm).generation != generation {
                    return;
                }
                match result {
                    Ok(session) => app.scrobbling_connected(Service::LastFm, session),
                    Err(Error::NotYetAllowed | Error::Failed(_)) if since.elapsed() < POLL_FOR => {
                        let weak = Rc::downgrade(app);
                        Timer::single_shot(POLL_EVERY, move || {
                            if let Some(app) = weak.upgrade() {
                                app.poll_lastfm(token, generation, since);
                            }
                        });
                    }
                    Err(e) => app.scrobbling_not_connected(Service::LastFm, &e),
                }
            },
        );
    }

    /// Connects ListenBrainz with the user token pasted in Settings.
    pub(in crate::app) fn connect_listenbrainz(self: &Rc<Self>, token: &str) {
        let generation = self.begin_scrobbling_connect(Service::ListenBrainz);
        let token = token.trim().to_owned();
        self.spawn(crate::listenbrainz::validate(token), move |app, result| {
            if app.link(Service::ListenBrainz).generation != generation {
                return;
            }
            match result {
                Ok(session) => app.scrobbling_connected(Service::ListenBrainz, session),
                Err(e) => app.scrobbling_not_connected(Service::ListenBrainz, &e),
            }
        });
    }

    fn scrobbling_connected(self: &Rc<Self>, service: Service, session: Session) {
        service.save_session(&session);
        self.toast(tr!("Scrobbling to {} as {}", service.name(), session.name));
        {
            let mut link = self.link_mut(service);
            link.pending.for_account(&session.name);
            link.pending.save();
            link.session = Some(session);
        }
        self.show_scrobbling_connecting(service, false);
        self.show_scrobbling_account(service);
        self.send_scrobbles_to(service);
    }

    fn scrobbling_not_connected(self: &Rc<Self>, service: Service, error: &Error) {
        let name = service.name();
        log::warn!("could not connect {name}: {error}");
        self.show_scrobbling_connecting(service, false);
        self.toast(match error {
            // Only a token can be refused while connecting.
            Error::SignedOut => tr!("{} didn't accept that token.", name),
            _ => tr!("Couldn't connect to {}. Try again in Settings.", name),
        });
    }

    /// Disconnecting drops unsent plays so no other account gets them;
    /// cancelling a wait keeps a revoked account's.
    pub(in crate::app) fn disconnect_scrobbling(&self, service: Service) {
        let connected = self.link(service).session.is_some();
        self.end_scrobbling(service);
        if connected {
            let pending = &mut self.link_mut(service).pending;
            pending.clear();
            pending.save();
        }
    }

    /// Forgets the account's session, and any reply on its way for it.
    fn end_scrobbling(&self, service: Service) {
        let none_left = self.state.borrow_mut().scrobbler.end_service(service);
        if none_left {
            self.cancel_now_playing_scrobble();
        }
        service.remove_session();
        self.show_scrobbling_connecting(service, false);
        self.show_scrobbling_account(service);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{ArtistRef, Episode};

    fn sample_play(track: &str) -> Play {
        Play {
            artist: "Artist".into(),
            track: track.into(),
            album: Some("Album".into()),
            duration: Some(180),
            timestamp: 1_750_000_000,
            local: false,
        }
    }

    fn sample_track(id: &str, artist: &str, title: &str) -> Track {
        Track {
            id: id.into(),
            title: title.into(),
            artists: if artist.is_empty() {
                Vec::new()
            } else {
                vec![ArtistRef {
                    id: None,
                    name: artist.into(),
                }]
            },
            ..Default::default()
        }
    }

    fn sample_session(name: &str) -> Session {
        Session {
            name: name.into(),
            key: format!("{name}-key"),
        }
    }

    fn connected_lastfm_scrobbler() -> Scrobbler {
        let mut scrobbler = Scrobbler::default();
        let link = &mut scrobbler.links[Service::LastFm as usize];
        link.session = Some(sample_session("alice"));
        link.generation = 3;
        scrobbler
    }

    #[test]
    fn debounced_now_playing_survives_pause_fires_once_and_drops_on_skip_or_cancel() {
        let mut scrobbler = Scrobbler::default();
        let play = sample_play("Song A");
        scrobbler.now_playing_pending = Some((7, play.clone()));

        // Pausing holds the pending update without firing or discarding it.
        assert_eq!(scrobbler.take_due_now_playing(7, true), None);
        assert!(scrobbler.now_playing_pending.is_some());

        // Advancing to another generation (skip within 4 s) refuses to fire the old play.
        assert_eq!(scrobbler.take_due_now_playing(8, false), None);
        assert!(scrobbler.now_playing_pending.is_some());

        // Matching generation when unpaused fires once and clears pending.
        assert_eq!(scrobbler.take_due_now_playing(7, false), Some(play));
        assert_eq!(scrobbler.take_due_now_playing(7, false), None);

        // Explicit cancellation (skip, stop or disconnect) drops pending immediately.
        scrobbler.now_playing_pending = Some((9, sample_play("Song B")));
        scrobbler.cancel_now_playing();
        assert_eq!(scrobbler.take_due_now_playing(9, false), None);
    }

    #[test]
    fn carried_now_playing_generation_fires_once_without_resetting_playing() {
        let mut scrobbler = Scrobbler::default();
        let play = sample_play("Song A");
        scrobbler.playing = Some((play.clone(), 50));
        scrobbler.now_playing_pending = Some((7, play.clone()));

        // restarting within 4 s moves the pending generation onto the reopened play
        scrobbler.carry_now_playing_generation(7, 8);
        assert!(!scrobbler.has_pending_now_playing(7));
        assert!(scrobbler.has_pending_now_playing(8));
        assert_eq!(scrobbler.playing.as_ref().map(|(p, _)| p), Some(&play));
        assert_eq!(scrobbler.take_due_now_playing(7, false), None);
        assert_eq!(scrobbler.take_due_now_playing(8, true), None);

        // a second restart before first sound carries cleanly again and fires once under the latest generation
        scrobbler.carry_now_playing_generation(8, 9);
        assert!(scrobbler.has_pending_now_playing(9));
        assert_eq!(scrobbler.take_due_now_playing(9, false), Some(play.clone()));
        assert_eq!(scrobbler.take_due_now_playing(9, false), None);
        assert!(!scrobbler.has_pending_now_playing(9));
        assert_eq!(scrobbler.playing, Some((play, 50)));
    }

    #[test]
    fn carry_now_playing_generation_ignores_mismatch_and_empty_pending() {
        let mut scrobbler = Scrobbler::default();
        scrobbler.carry_now_playing_generation(7, 8);
        assert_eq!(scrobbler.now_playing_pending, None);
        assert_eq!(scrobbler.take_due_now_playing(8, false), None);

        let play = sample_play("Song B");
        scrobbler.playing = Some((play.clone(), 50));
        scrobbler.now_playing_pending = Some((7, play.clone()));

        // a mismatched source generation leaves pending untouched
        scrobbler.carry_now_playing_generation(6, 8);
        assert!(scrobbler.has_pending_now_playing(7));
        assert!(!scrobbler.has_pending_now_playing(8));
        assert_eq!(scrobbler.take_due_now_playing(8, false), None);
        assert_eq!(scrobbler.take_due_now_playing(7, false), Some(play.clone()));
        assert_eq!(scrobbler.playing, Some((play, 50)));
    }

    #[test]
    fn playing_uses_snapshotted_scrobble_percent_and_counts_once() {
        let secs = Duration::from_secs;
        let mut scrobbler = Scrobbler::default();

        let play25 = sample_play("Song 25");
        scrobbler.playing = Some((play25.clone(), 25));
        assert_eq!(scrobbler.take_counted_play(secs(44), secs(180)), None);
        assert!(scrobbler.playing.is_some());
        assert_eq!(
            scrobbler.take_counted_play(secs(45), secs(180)),
            Some(play25)
        );
        assert_eq!(scrobbler.take_counted_play(secs(90), secs(180)), None);

        let play90 = sample_play("Song 90");
        scrobbler.playing = Some((play90.clone(), 90));
        assert_eq!(scrobbler.take_counted_play(secs(90), secs(180)), None);
        assert_eq!(scrobbler.take_counted_play(secs(161), secs(180)), None);
        assert_eq!(
            scrobbler.take_counted_play(secs(162), secs(180)),
            Some(play90)
        );
        assert_eq!(scrobbler.take_counted_play(secs(180), secs(180)), None);

        // four minutes still caps long tracks even at 90%
        let long_play = sample_play("Long Song");
        scrobbler.playing = Some((long_play.clone(), 90));
        assert_eq!(scrobbler.take_counted_play(secs(239), secs(1200)), None);
        assert_eq!(
            scrobbler.take_counted_play(secs(240), secs(1200)),
            Some(long_play)
        );
    }

    #[test]
    fn love_queue_coalesces_in_place_and_runs_one_at_a_time() {
        let mut scrobbler = connected_lastfm_scrobbler();
        let mut a = sample_track("a", "Artist A", "Song A");
        a.artists.push(ArtistRef {
            id: None,
            name: "Featured".into(),
        });
        let b = sample_track("b", "Artist B", "Song B");

        // rapid toggles coalesce in place while keeping FIFO order and first artist
        assert!(scrobbler.enqueue_love(&a, true, true));
        assert!(scrobbler.enqueue_love(&b, true, true));
        assert!(scrobbler.enqueue_love(&a, false, true));
        assert_eq!(scrobbler.loves.len(), 2);
        assert_eq!(
            scrobbler.loves[0],
            Love {
                id: "a".into(),
                artist: "Artist A".into(),
                track: "Song A".into(),
                loved: false,
                tries: 0,
            }
        );
        assert_eq!(
            scrobbler.loves[1],
            Love {
                id: "b".into(),
                artist: "Artist B".into(),
                track: "Song B".into(),
                loved: true,
                tries: 0,
            }
        );

        let (session, generation, first) = scrobbler.take_next_love().unwrap();
        assert_eq!(session.name, "alice");
        assert_eq!(session.key, "alice-key");
        assert_eq!(generation, 3);
        assert_eq!(first.id, "a");
        assert!(!first.loved);
        assert!(scrobbler.loving);

        // strictly one in-flight request while loving is true
        assert!(scrobbler.take_next_love().is_none());

        // toggling a again while its first request is in flight queues behind b
        assert!(scrobbler.enqueue_love(&a, true, true));
        assert_eq!(scrobbler.loves.len(), 2);
        assert_eq!(scrobbler.loves[0].id, "b");
        assert_eq!(scrobbler.loves[1].id, "a");
        assert!(scrobbler.loves[1].loved);

        scrobbler.loving = false;
        let (_, _, second) = scrobbler.take_next_love().unwrap();
        assert_eq!(second.id, "b");
        assert!(second.loved);
        assert!(scrobbler.take_next_love().is_none());

        scrobbler.loving = false;
        let (_, _, third) = scrobbler.take_next_love().unwrap();
        assert_eq!(third.id, "a");
        assert!(third.loved);

        scrobbler.loving = false;
        assert!(scrobbler.take_next_love().is_none());
        assert!(!scrobbler.loving);
    }

    #[test]
    fn love_queue_ignores_disabled_disconnected_episodes_and_missing_metadata() {
        let mut scrobbler = connected_lastfm_scrobbler();
        let song = sample_track("s", "Artist", "Song");

        assert!(!scrobbler.enqueue_love(&song, true, false));
        assert!(scrobbler.loves.is_empty());

        let mut episode = sample_track("e", "Show", "Episode 1");
        episode.episode = Some(Box::new(Episode::default()));
        assert!(!scrobbler.enqueue_love(&episode, true, true));
        assert!(scrobbler.loves.is_empty());

        let no_artist = sample_track("na", "", "Song");
        assert!(!scrobbler.enqueue_love(&no_artist, true, true));

        let blank_artist = Track {
            id: "ba".into(),
            title: "Song".into(),
            artists: vec![ArtistRef {
                id: None,
                name: String::new(),
            }],
            ..Default::default()
        };
        assert!(!scrobbler.enqueue_love(&blank_artist, true, true));

        let no_title = sample_track("nt", "Artist", "");
        assert!(!scrobbler.enqueue_love(&no_title, true, true));
        assert!(scrobbler.loves.is_empty());

        // ListenBrainz alone never queues Last.fm loves
        let mut lb_only = Scrobbler::default();
        lb_only.links[Service::ListenBrainz as usize].session = Some(sample_session("bob"));
        assert!(!lb_only.enqueue_love(&song, true, true));
        assert!(lb_only.loves.is_empty());
    }

    #[test]
    fn disconnecting_lastfm_clears_queued_loves_without_affecting_listenbrainz_disconnect() {
        let mut scrobbler = connected_lastfm_scrobbler();
        scrobbler.links[Service::ListenBrainz as usize].session = Some(sample_session("bob"));
        let a = sample_track("a", "Artist A", "Song A");
        let b = sample_track("b", "Artist B", "Song B");

        assert!(scrobbler.enqueue_love(&a, true, true));
        assert!(scrobbler.enqueue_love(&b, false, true));
        assert_eq!(scrobbler.loves.len(), 2);

        // disconnecting ListenBrainz keeps Last.fm's session and queued loves intact
        assert!(!scrobbler.end_service(Service::ListenBrainz));
        assert!(scrobbler.links[Service::LastFm as usize].session.is_some());
        assert_eq!(scrobbler.loves.len(), 2);

        // disconnecting Last.fm bumps generation, clears session, and drops queued loves
        assert!(scrobbler.end_service(Service::LastFm));
        assert!(scrobbler.links[Service::LastFm as usize].session.is_none());
        assert_eq!(scrobbler.links[Service::LastFm as usize].generation, 4);
        assert!(scrobbler.loves.is_empty());

        // defensive check: take_next_love also drops queued items if Last.fm is signed out
        scrobbler.loves.push_back(Love {
            id: "x".into(),
            artist: "Artist".into(),
            track: "Song".into(),
            loved: true,
            tries: 0,
        });
        assert!(scrobbler.take_next_love().is_none());
        assert!(scrobbler.loves.is_empty());
    }

    #[test]
    fn failed_love_is_retried_first_and_takes_a_later_unlove() {
        let mut scrobbler = connected_lastfm_scrobbler();
        let a = sample_track("a", "Artist A", "Song A");
        let b = sample_track("b", "Artist B", "Song B");
        assert!(scrobbler.enqueue_love(&a, true, true));
        assert!(scrobbler.enqueue_love(&b, true, true));

        let (_, generation, failed) = scrobbler.take_next_love().unwrap();
        scrobbler.loving = false;
        assert!(scrobbler.retry_love(failed, generation));
        // the unlove made while the retry waits replaces it in place
        assert!(scrobbler.enqueue_love(&a, false, true));
        assert_eq!(scrobbler.loves.len(), 2);
        let (_, _, retried) = scrobbler.take_next_love().unwrap();
        assert_eq!(
            (retried.id.as_str(), retried.loved, retried.tries),
            ("a", false, 1)
        );
        scrobbler.loving = false;

        // a newer toggle for the same song wins over the failed one
        assert!(scrobbler.enqueue_love(&a, true, true));
        assert!(!scrobbler.retry_love(retried, generation));
        assert_eq!(scrobbler.loves.len(), 2);

        // retries stop at the bound or once the account changes
        let (_, _, mut capped) = scrobbler.take_next_love().unwrap();
        assert_eq!(capped.id, "b");
        capped.tries = LOVE_RETRIES;
        assert!(!scrobbler.retry_love(capped, generation));
        scrobbler.loving = false;
        let (_, _, stale) = scrobbler.take_next_love().unwrap();
        assert!(!scrobbler.retry_love(stale, generation + 1));
        assert!(scrobbler.loves.is_empty());
    }
}
