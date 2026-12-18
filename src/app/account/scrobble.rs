//! Scrobbling to Last.fm and ListenBrainz: connecting the accounts, and
//! logging each song once enough of it has been heard.

use std::{
    cell::{Cell, Ref, RefMut},
    collections::VecDeque,
    rc::Rc,
    time::{Duration, Instant},
};

use slint::{SharedString, Timer};
use tokio::task::AbortHandle;

use crate::api::Track;
use crate::app::App;
use crate::i18n::tr;
use crate::lastfm;
use crate::platform::network;
use crate::scrobbling::{self, Error, Pending, Play, Service, Session};

/// Polling for access allowed in the browser. The token lasts an hour, and
/// someone who first has to sign up or reset a password can take a while.
const POLL_EVERY: Duration = Duration::from_secs(3);
const POLL_FOR: Duration = Duration::from_secs(20 * 60);
const POLL_RATE_LIMIT_CAP: Duration = Duration::from_secs(30);
const RETRY_AFTER: Duration = Duration::from_secs(60);
const RETRY_AT_MOST: Duration = Duration::from_secs(30 * 60);
const BASE_RATE_LIMIT_BACKOFF: Duration = Duration::from_secs(1);
/// Debounce before sending `nowPlaying` so quick skips never hit scrobble services.
const NOW_PLAYING_DELAY: Duration = Duration::from_secs(4);
/// Retries of a love Last.fm failed to take, a minute apart.
const LOVE_RETRIES: u8 = 3;

/// One service's account and the plays it has yet to take.
struct Link {
    session: Option<Session>,
    pending: Pending,
    sending: bool,
    /// After a refused batch, this many go one by one to find the bad play.
    singles: usize,
    /// Bumped on connect and disconnect, so late replies are ignored.
    generation: u64,
    /// In-flight `nowPlaying` HTTP request, aborted on skip, drain, disconnect or offline.
    now_playing_abort: Option<AbortHandle>,
    /// Next transient failure backoff wait, doubling up to `RETRY_AT_MOST`.
    retry_wait: Duration,
    /// Next scheduled retry deadline for this service.
    retry_at: Option<Instant>,
    /// Active server rate-limit cooldown that new scrobbles cannot bypass.
    rate_limited_until: Option<Instant>,
    /// Minimum backoff applied to consecutive server rate-limit responses.
    rate_limit_backoff: Duration,
}

impl Default for Link {
    fn default() -> Self {
        Self {
            session: None,
            pending: Pending::default(),
            sending: false,
            singles: 0,
            generation: 0,
            now_playing_abort: None,
            retry_wait: RETRY_AFTER,
            retry_at: None,
            rate_limited_until: None,
            rate_limit_backoff: BASE_RATE_LIMIT_BACKOFF,
        }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.cancel_now_playing();
    }
}

impl Link {
    fn load(service: Service) -> Self {
        let session = service.load_session();
        let mut pending = service.pending();
        if let Some(session) = &session {
            pending.for_account(&session.name);
        }
        let mut link = Self::default();
        link.session = session;
        link.pending = pending;
        link
    }

    fn cancel_now_playing(&mut self) {
        if let Some(handle) = self.now_playing_abort.take() {
            handle.abort();
        }
    }

    fn reset_backoff(&mut self) {
        self.retry_wait = RETRY_AFTER;
        self.retry_at = None;
        self.rate_limited_until = None;
        self.rate_limit_backoff = BASE_RATE_LIMIT_BACKOFF;
    }

    /// Computes and records the next retry deadline with exponential backoff or server wait.
    fn record_retry(&mut self, server_wait: Option<Duration>, now: Instant) -> Instant {
        let wait = if let Some(server) = server_wait {
            let clamped = server.max(self.rate_limit_backoff).min(RETRY_AT_MOST);
            self.rate_limit_backoff =
                (self.rate_limit_backoff.max(Duration::from_millis(1)) * 2).min(RETRY_AT_MOST);
            clamped
        } else {
            let wait = self.retry_wait;
            self.retry_wait = (wait * 2).min(RETRY_AT_MOST);
            wait
        };
        let deadline = now + wait;
        if server_wait.is_some() {
            self.rate_limited_until = Some(deadline);
        }
        self.retry_at = Some(deadline);
        deadline
    }

    /// True if this service may send now; `forced` bypasses transient backoff, never rate limits.
    fn ready_to_send(&mut self, now: Instant, forced: bool) -> bool {
        if let Some(until) = self.rate_limited_until {
            if now < until {
                return false;
            }
            self.rate_limited_until = None;
        }
        if !forced
            && let Some(until) = self.retry_at
            && now < until
        {
            return false;
        }
        self.retry_at = None;
        true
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
    love_retry_at: Option<Instant>,
    /// Whether `love_retry_at` is Last.fm's own cooldown, which new likes must wait out.
    love_rate_limited: bool,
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

    /// A new like skips a failed love's wait, never a rate limit's.
    fn skip_love_wait(&mut self) {
        if !self.love_rate_limited {
            self.love_retry_at = None;
        }
    }

    /// Forgets the service's session, true when none is left connected.
    fn end_service(&mut self, service: Service) -> bool {
        let link = &mut self.links[service as usize];
        link.generation += 1;
        link.session = None;
        link.singles = 0;
        link.cancel_now_playing();
        link.reset_backoff();
        if service == Service::LastFm {
            self.loves.clear();
            self.love_retry_at = None;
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
        for link in &mut self.links {
            link.cancel_now_playing();
        }
    }

    /// Earliest pending retry or rate-limit deadline across all connected services and loves.
    fn next_retry_deadline(&self) -> Option<Instant> {
        let link_due = self
            .links
            .iter()
            .filter(|l| l.session.is_some() && !l.pending.is_empty())
            .filter_map(|l| match (l.retry_at, l.rate_limited_until) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (Some(a), None) | (None, Some(a)) => Some(a),
                (None, None) => None,
            });
        let love_due = (!self.loves.is_empty())
            .then_some(self.love_retry_at)
            .flatten();
        link_due.chain(love_due).min()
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

    /// Cancels any unsent or in-flight `nowPlaying` update on skip, stop, offline or disconnect.
    pub(in crate::app) fn cancel_now_playing_scrobble(&self) {
        self.scrobble_now_playing_timer.stop();
        self.state.borrow_mut().scrobbler.cancel_now_playing();
    }

    fn send_pending_now_playing(self: &Rc<Self>) {
        if network::offline() || network::metered() {
            self.state.borrow_mut().scrobbler.cancel_now_playing();
            return;
        }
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
                .zip(&mut scrobbler.links)
                .filter_map(|(service, link)| {
                    link.cancel_now_playing();
                    Some((service, link.session.clone()?, link.generation))
                })
                .collect();
            (play, sends)
        };
        for (service, session, generation) in sends {
            let play = play.clone();
            let task_id = Rc::new(Cell::new(None::<tokio::task::Id>));
            let expected = Rc::clone(&task_id);
            let handle = self.spawn(
                async move { service.now_playing(&session, &play).await },
                move |app, result| {
                    {
                        let mut link = app.link_mut(service);
                        if link
                            .now_playing_abort
                            .as_ref()
                            .is_some_and(|h| Some(h.id()) == expected.get())
                        {
                            link.now_playing_abort = None;
                        }
                    }
                    app.scrobble_answered(service, result, generation);
                },
            );
            task_id.set(Some(handle.id()));
            self.link_mut(service).now_playing_abort = Some(handle);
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
        self.send_scrobbles_inner(true);
    }

    /// Loves or unloves a liked or unliked song on Last.fm.
    pub(in crate::app) fn scrobble_love(self: &Rc<Self>, track: &Track, loved: bool) {
        let queued = {
            let mut state = self.state.borrow_mut();
            let enabled = state.settings.lastfm_love;
            state.scrobbler.enqueue_love(track, loved, enabled)
        };
        if queued {
            self.state.borrow_mut().scrobbler.skip_love_wait();
            self.send_next_love();
        }
    }

    fn send_next_love(self: &Rc<Self>) {
        if network::offline() {
            return;
        }
        let now = Instant::now();
        let next = {
            let scrobbler = &mut self.state.borrow_mut().scrobbler;
            if scrobbler.love_retry_at.is_some_and(|at| now < at) {
                None
            } else {
                scrobbler.love_retry_at = None;
                scrobbler.take_next_love()
            }
        };
        let Some((session, generation, love)) = next else {
            self.schedule_scrobble_retry();
            return;
        };
        let (artist, track, loved) = (love.artist.clone(), love.track.clone(), love.loved);
        self.spawn(
            async move { lastfm::love(&session, &artist, &track, loved).await },
            move |app, result| {
                let rate_limited = matches!(result, Err(Error::RateLimited(_)));
                let retry_wait = {
                    let scrobbler = &mut app.state.borrow_mut().scrobbler;
                    scrobbler.loving = false;
                    let wait = match &result {
                        Err(Error::RateLimited(wait)) => Some((*wait).min(RETRY_AT_MOST)),
                        Err(Error::Failed(_)) => Some(RETRY_AFTER),
                        _ => None,
                    };
                    // A rate limit holds the next love back even when this one isn't retried.
                    let retried = wait.is_some() && scrobbler.retry_love(love, generation);
                    wait.filter(|_| retried || rate_limited)
                };
                app.scrobble_answered(Service::LastFm, result, generation);
                if let Some(wait) = retry_wait {
                    {
                        let scrobbler = &mut app.state.borrow_mut().scrobbler;
                        scrobbler.love_retry_at = Some(Instant::now() + wait);
                        scrobbler.love_rate_limited = rate_limited;
                    }
                    app.schedule_scrobble_retry();
                } else {
                    app.send_next_love();
                }
            },
        );
    }

    /// Sends every service its pending plays, and Last.fm any waiting loves.
    pub(in crate::app) fn send_scrobbles(self: &Rc<Self>) {
        self.send_scrobbles_inner(false);
    }

    fn send_scrobbles_inner(self: &Rc<Self>, forced: bool) {
        if network::offline() {
            self.scrobble_timer.stop();
            return;
        }
        for service in Service::ALL {
            self.send_scrobbles_to(service, forced);
        }
        self.send_next_love();
        self.schedule_scrobble_retry();
    }

    /// Sends the oldest pending plays, then the rest, saving them once the
    /// service answers.
    fn send_scrobbles_to(self: &Rc<Self>, service: Service, forced: bool) {
        if network::offline() {
            return;
        }
        let now = Instant::now();
        let (session, batch, generation) = {
            let mut link = self.link_mut(service);
            if link.sending || link.pending.is_empty() {
                return;
            }
            let Some(session) = link.session.clone() else {
                return;
            };
            if !link.ready_to_send(now, forced) {
                drop(link);
                self.schedule_scrobble_retry();
                return;
            }
            link.cancel_now_playing();
            link.sending = true;
            let one = link.singles > 0;
            let batch = link.pending.begin_batch(one);
            (session, batch, link.generation)
        };
        let batch_len = batch.len();
        self.spawn(
            async move { service.scrobble(&session, &batch).await },
            move |app, result| {
                let (more, save) = {
                    let link = &mut *app.link_mut(service);
                    link.sending = false;
                    let now = Instant::now();
                    let more = match &result {
                        // An earlier account's reply; send what queued behind it.
                        _ if link.generation != generation => true,
                        Ok(()) => {
                            link.pending.finish_batch();
                            link.singles = link.singles.saturating_sub(1);
                            link.reset_backoff();
                            true
                        }
                        // One play spoils a batch; find it, and drop it alone.
                        Err(Error::Rejected(_)) if batch_len > 1 => {
                            link.singles = batch_len;
                            true
                        }
                        // Wait, so a refusal not about the play costs one a minute, not all.
                        Err(Error::Rejected(e)) => {
                            log::warn!("{} refused a play: {e}", service.name());
                            link.pending.finish_batch();
                            link.singles = link.singles.saturating_sub(1);
                            link.reset_backoff();
                            if !link.pending.is_empty() {
                                link.record_retry(None, now);
                            }
                            false
                        }
                        Err(Error::RateLimited(wait)) => {
                            if !link.pending.is_empty() {
                                link.record_retry(Some(*wait), now);
                            }
                            false
                        }
                        Err(Error::SignedOut) => false,
                        Err(_) => {
                            if !link.pending.is_empty() {
                                link.record_retry(None, now);
                            }
                            false
                        }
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
                    Some(true) => app.send_scrobbles_to(service, false),
                    Some(false) => app.schedule_scrobble_retry(),
                    None => {}
                }
            },
        );
    }

    /// Arms `scrobble_timer` for the earliest pending service or love retry deadline when online.
    fn schedule_scrobble_retry(self: &Rc<Self>) {
        if network::offline() {
            self.scrobble_timer.stop();
            return;
        }
        let Some(deadline) = self.state.borrow().scrobbler.next_retry_deadline() else {
            return;
        };
        let wait = deadline.saturating_duration_since(Instant::now());
        if wait.is_zero() {
            self.send_scrobbles_inner(false);
        } else {
            self.after(&self.scrobble_timer, wait, |app| {
                app.send_scrobbles_inner(false)
            });
        }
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
                    Err(Error::RateLimited(wait)) if since.elapsed() < POLL_FOR => {
                        let weak = Rc::downgrade(app);
                        Timer::single_shot(wait.min(POLL_RATE_LIMIT_CAP), move || {
                            if let Some(app) = weak.upgrade() {
                                app.poll_lastfm(token, generation, since);
                            }
                        });
                    }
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
            link.reset_backoff();
        }
        self.show_scrobbling_connecting(service, false);
        self.show_scrobbling_account(service);
        self.send_scrobbles_to(service, true);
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

    #[test]
    fn new_like_skips_a_failed_loves_wait_but_not_a_rate_limit() {
        let mut scrobbler = Scrobbler::default();
        let until = Instant::now() + Duration::from_secs(600);
        scrobbler.love_retry_at = Some(until);
        scrobbler.love_rate_limited = true;
        scrobbler.skip_love_wait();
        assert_eq!(scrobbler.love_retry_at, Some(until));
        scrobbler.love_rate_limited = false;
        scrobbler.skip_love_wait();
        assert!(scrobbler.love_retry_at.is_none());
    }

    #[test]
    fn per_service_backoff_doubles_and_rate_limit_cannot_be_bypassed() {
        let mut link = Link::default();
        let t0 = Instant::now();

        // Transient failure backoff starts at 60 s and doubles up to 30 min.
        let d1 = link.record_retry(None, t0);
        assert_eq!(d1.duration_since(t0), Duration::from_secs(60));
        assert!(!link.ready_to_send(t0 + Duration::from_secs(30), false));
        // A new scrobble (forced) may bypass transient backoff.
        assert!(link.ready_to_send(t0 + Duration::from_secs(30), true));

        let d2 = link.record_retry(None, t0);
        assert_eq!(d2.duration_since(t0), Duration::from_secs(120));

        // Server rate-limit cooldown cannot be bypassed even when forced by a new scrobble.
        let rl1 = link.record_retry(Some(Duration::from_secs(45)), t0);
        assert_eq!(rl1.duration_since(t0), Duration::from_secs(45));
        assert!(!link.ready_to_send(t0 + Duration::from_secs(10), true));
        assert!(!link.ready_to_send(t0 + Duration::from_secs(10), false));
        // Once expired, sending resumes and clears the cooldown.
        assert!(link.ready_to_send(t0 + Duration::from_secs(45), false));
        assert!(link.rate_limited_until.is_none());

        // Reset restores initial waits.
        link.reset_backoff();
        assert_eq!(link.retry_wait, RETRY_AFTER);
        assert_eq!(link.rate_limit_backoff, BASE_RATE_LIMIT_BACKOFF);
        assert!(link.retry_at.is_none());
        assert!(link.rate_limited_until.is_none());
    }
}
