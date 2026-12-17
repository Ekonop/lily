use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex, PoisonError,
        mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde_json::Value;
use url::Url;

use ipc::{Activity, ActivityType, Assets, Button, Ipc, OP_CLOSE, StatusDisplayType, Timestamps};

use crate::settings::DiscordDisplay;

mod ipc;

const DISCORD_CLIENT_ID: &str = "1282436714408841276";

/// Coalesces the burst of events a track change produces.
const DEBOUNCE: Duration = Duration::from_secs(1);
/// Discord accepts five activity updates per 20 seconds.
const RATE_LIMIT_COUNT: usize = 5;
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(20);
/// Pear clears the activity after ten minutes paused.
const PAUSED_CLEAR_AFTER: Duration = Duration::from_secs(10 * 60);
/// While an activity is shown, pings Discord this often so a restarted
/// client gets the activity back without waiting for the next player event.
const HEARTBEAT: Duration = Duration::from_secs(15);
const RECONNECT_MIN: Duration = Duration::from_secs(2);
const RECONNECT_MAX: Duration = Duration::from_secs(60);
/// How long a pipe must stay up before the reconnect backoff starts over.
const STABLE_CONNECTION: Duration = Duration::from_secs(60);
/// Start times closer than this are the same playback position, matching
/// Pear's seek threshold.
const SEEK_TOLERANCE_MS: i64 = 2_000;
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);
// Worker thread exits after sitting idle for a minute with nothing wanted or shown.
const IDLE_EXIT: Duration = Duration::from_secs(60);
const WORKER_STACK_BYTES: usize = 256 * 1024;

/// Discord validates text as JavaScript strings, so limits are in UTF-16 code
/// units: emoji and other astral characters count twice.
const TEXT_MIN_UNITS: usize = 2;
const TEXT_MAX_UNITS: usize = 128;
const TEXT_FILLER: char = '\u{3164}';
const ELLIPSIS: char = '…';
const URL_MAX_CHARS: usize = 256;
/// Longer artwork URLs are refused before parsing, ahead of trimming to `URL_MAX_CHARS`.
const RAW_ARTWORK_MAX_BYTES: usize = 4096;
const PAUSED_TEXT: &str = "Paused";
const LISTEN_BUTTON_LABEL: &str = "Listen on YouTube Music";
const WATCH_URL: &str = "https://music.youtube.com/watch?v=";

const EVENT_ERROR: &str = "ERROR";

/// Longer than any track or podcast episode YouTube Music serves.
const MAX_DURATION_SECS: f64 = 24.0 * 60.0 * 60.0;
/// currentTime can run marginally past duration as a track ends.
const POSITION_SLACK_SECS: f64 = 5.0;
const ARTWORK_DOMAINS: &[&str] = &["ytimg.com", "googleusercontent.com", "ggpht.com"];

pub struct Track {
    pub video_id: String,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub artwork_url: Option<String>,
    pub duration: f64,
    pub position: f64,
    pub paused: bool,
}

/// Extra playback context and user preferences for a Discord presence update.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Options {
    pub buffering: bool,
    pub episode: bool,
    pub speed: f64,
    pub display: DiscordDisplay,
    pub show_paused: bool,
    pub show_button: bool,
    pub hide_episodes: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            buffering: false,
            episode: false,
            speed: 1.0,
            display: DiscordDisplay::Song,
            show_paused: true,
            show_button: true,
            hide_episodes: false,
        }
    }
}

#[derive(Clone)]
struct Presence {
    url: String,
    title: String,
    artist: Option<String>,
    album: Option<String>,
    artwork_url: Option<String>,
    paused: bool,
    display: DiscordDisplay,
    show_button: bool,
    /// Start and end in Unix milliseconds, absent while paused or buffering.
    span: Option<(i64, i64)>,
}

enum Message {
    Update(Option<Presence>),
    Shutdown(SyncSender<()>),
}

fn unix_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

pub(crate) fn clamp_text_within(text: &str, max_units: usize, min_units: usize) -> Option<String> {
    let text = text.trim();
    if text.is_empty() || max_units == 0 {
        return None;
    }
    let mut clamped = if utf16_len(text) <= max_units {
        text.to_owned()
    } else {
        let budget = max_units.saturating_sub(ELLIPSIS.len_utf16());
        let mut used = 0;
        let end = text
            .char_indices()
            .find_map(|(i, c)| {
                used += c.len_utf16();
                (used > budget).then_some(i)
            })
            .unwrap_or(text.len());
        format!("{}{ELLIPSIS}", text[..end].trim_end())
    };
    let short_by = min_units.min(max_units).saturating_sub(utf16_len(&clamped));
    clamped.extend(std::iter::repeat_n(TEXT_FILLER, short_by));
    Some(clamped)
}

fn clamp_text(text: &str) -> Option<String> {
    clamp_text_within(text, TEXT_MAX_UNITS, TEXT_MIN_UNITS)
}

fn format_speed(speed: f64) -> Option<String> {
    if !speed.is_finite() || speed < 0.05 || (speed - 1.0).abs() <= 0.01 {
        return None;
    }
    let mut text = format!("{speed:.2}");
    while text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    Some(text)
}

/// Formats `details` with an optional `[1.25×]` speed badge, reserving UTF-16 budget first.
fn format_details(title: &str, speed: f64) -> Option<String> {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rate) = format_speed(speed) {
        let badge = format!(" [{rate}×]");
        let title_budget = TEXT_MAX_UNITS.saturating_sub(utf16_len(&badge));
        if title_budget >= TEXT_MIN_UNITS {
            let clamped = clamp_text_within(trimmed, title_budget, 1)?;
            return clamp_text(&format!("{clamped}{badge}"));
        }
    }
    clamp_text(trimmed)
}

/// Standard YouTube thumbnail filenames whose `sqp`/`rs` params can be safely dropped.
const STANDARD_YTIMG_FILES: &[&str] = &[
    "default.jpg",
    "mqdefault.jpg",
    "hqdefault.jpg",
    "sddefault.jpg",
    "maxresdefault.jpg",
];

/// Strips `sqp` and `rs` query params from standard `/vi/<id>/<name>.jpg` thumbnails.
fn strip_ytimg_query_params(url: &mut Url) {
    let Some(host) = url.host_str() else {
        return;
    };
    if host != "ytimg.com" && !host.ends_with(".ytimg.com") {
        return;
    }
    let mut segs = url.path().split('/').filter(|s| !s.is_empty());
    let is_standard = segs.next() == Some("vi")
        && segs.next().is_some_and(crate::api::is_video_id)
        && segs
            .next()
            .is_some_and(|file| STANDARD_YTIMG_FILES.contains(&file))
        && segs.next().is_none();
    if !is_standard || url.query().is_none() {
        return;
    }
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| k != "sqp" && k != "rs")
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if kept.is_empty() {
        url.set_query(None);
    } else {
        let mut pairs = url.query_pairs_mut();
        pairs.clear();
        for (k, v) in kept {
            pairs.append_pair(&k, &v);
        }
    }
}

/// Accepts https URLs on YouTube's image hosts only, as Discord fetches the
/// artwork itself. Strips `sqp`/`rs` from standard ytimg URLs before the length check.
fn trusted_artwork_url(raw: &str) -> Option<String> {
    if raw.len() > RAW_ARTWORK_MAX_BYTES {
        return None;
    }
    let mut url = Url::parse(raw).ok()?;
    if !crate::http::within(&url, ARTWORK_DOMAINS) {
        return None;
    }
    strip_ytimg_query_params(&mut url);
    let out: String = url.into();
    (out.len() <= URL_MAX_CHARS).then_some(out)
}

impl Track {
    fn validate_with(
        self,
        options: Options,
        now_ms: i64,
    ) -> Result<Option<Presence>, &'static str> {
        if (options.episode && options.hide_episodes) || (self.paused && !options.show_paused) {
            return Ok(None);
        }
        if !crate::api::is_video_id(&self.video_id) {
            return Err("malformed video ID");
        }
        if !(0.0..=MAX_DURATION_SECS).contains(&self.duration) {
            return Err("duration out of range");
        }
        let max_position = if self.duration > 0.0 {
            self.duration + POSITION_SLACK_SECS
        } else {
            MAX_DURATION_SECS
        };
        if !(0.0..=max_position).contains(&self.position) {
            return Err("position out of range");
        }
        let title = format_details(&self.title, options.speed).ok_or("missing title")?;
        let artist = clamp_text(&self.artist);

        let artwork_url = self.artwork_url.as_deref().and_then(|raw| {
            let trusted = trusted_artwork_url(raw);
            if trusted.is_none() {
                log::debug!("dropped untrusted artwork URL");
            }
            trusted
        });
        // Omit progress timestamps while buffering so Discord doesn't drift ahead of a stalled track.
        let span = (!self.paused && !options.buffering && self.duration > 0.0).then(|| {
            let start = now_ms - (self.position * 1000.0) as i64;
            (start, start + (self.duration * 1000.0) as i64)
        });
        Ok(Some(Presence {
            url: format!("{WATCH_URL}{}", self.video_id),
            title,
            artist,
            album: self.album.as_deref().and_then(clamp_text),
            artwork_url,
            paused: self.paused,
            display: options.display,
            show_button: options.show_button,
            span,
        }))
    }
}

impl Presence {
    fn looks_like(&self, other: &Self) -> bool {
        let spans_match = match (self.span, other.span) {
            (None, None) => true,
            (Some((a_start, a_end)), Some((b_start, b_end))) => {
                (a_start - b_start).abs() <= SEEK_TOLERANCE_MS
                    && (a_end - b_end).abs() <= SEEK_TOLERANCE_MS
            }
            _ => false,
        };
        spans_match
            && self.url == other.url
            && self.title == other.title
            && self.artist == other.artist
            && self.album == other.album
            && self.artwork_url == other.artwork_url
            && self.paused == other.paused
            && self.display == other.display
            && self.show_button == other.show_button
    }

    fn activity(&self) -> Activity<'_> {
        let status_display_type = match self.display {
            DiscordDisplay::Song => StatusDisplayType::Details,
            DiscordDisplay::Artist => match self.artist {
                Some(_) => StatusDisplayType::State,
                None => StatusDisplayType::Details,
            },
            DiscordDisplay::App => StatusDisplayType::Name,
        };
        // Skip assets when there is no artwork so Discord never gets an empty assets block.
        let assets = self.artwork_url.as_deref().map(|large_image| Assets {
            large_image,
            large_text: if self.paused {
                Some(PAUSED_TEXT)
            } else {
                self.album.as_deref()
            },
        });
        let buttons = self.show_button.then_some([Button {
            label: LISTEN_BUTTON_LABEL,
            url: self.url.as_str(),
        }]);
        let timestamps = self.span.map(|(start, end)| Timestamps { start, end });
        Activity {
            state: self.artist.as_deref(),
            details: self.title.as_str(),
            details_url: self.url.as_str(),
            timestamps,
            assets,
            buttons,
            activity_type: ActivityType::Listening,
            status_display_type,
        }
    }
}

/// Owns the Discord connection on its own thread so IPC never blocks the UI.
struct Worker {
    rx: Receiver<Message>,
    dormant: Arc<Mutex<Option<Receiver<Message>>>>,
    client: Option<Ipc>,
    connected_at: Option<Instant>,
    reconnect_at: Instant,
    backoff: Duration,
    wanted: Option<Presence>,
    shown: Option<Presence>,
    send_at: Option<Instant>,
    paused_since: Option<Instant>,
    idle_since: Option<Instant>,
    recent_sends: VecDeque<Instant>,
    last_contact: Instant,
}

impl Worker {
    fn with_dormant(rx: Receiver<Message>, dormant: Arc<Mutex<Option<Receiver<Message>>>>) -> Self {
        let now = Instant::now();
        Self {
            rx,
            dormant,
            client: None,
            connected_at: None,
            reconnect_at: now,
            backoff: RECONNECT_MIN,
            wanted: None,
            shown: None,
            send_at: None,
            paused_since: None,
            idle_since: None,
            recent_sends: VecDeque::with_capacity(RATE_LIMIT_COUNT),
            last_contact: now,
        }
    }

    #[cfg(test)]
    fn new(rx: Receiver<Message>) -> Self {
        Self::with_dormant(rx, Arc::new(Mutex::new(None)))
    }

    fn is_idle(&self) -> bool {
        self.wanted.is_none() && self.shown.is_none() && self.send_at.is_none()
    }

    fn apply_update(&mut self, presence: Option<Presence>, now: Instant) {
        // Clears bypass the 1 s debounce so pausing, stopping or toggling off clears straight away.
        let delay = if presence.is_some() {
            DEBOUNCE
        } else {
            Duration::ZERO
        };
        if presence.as_ref().is_some_and(|p| p.paused) {
            self.paused_since.get_or_insert(now);
        } else {
            self.paused_since = None;
        }
        self.wanted = presence;
        self.send_at = Some(now + delay);
        self.idle_since = None;
    }

    fn handle(&mut self, msg: Message) -> bool {
        match msg {
            Message::Update(presence) => {
                self.apply_update(presence, Instant::now());
                true
            }
            Message::Shutdown(ack) => {
                self.clear();
                let _ = ack.send(());
                false
            }
        }
    }

    fn run(mut self, first: Message) {
        if !self.handle(first) {
            return;
        }
        self.tick();
        loop {
            if self.is_idle()
                && self
                    .idle_since
                    .is_some_and(|since| Instant::now() >= since + IDLE_EXIT)
            {
                self.reset_backoff_if_stable(Instant::now());
                // Close the IPC pipe before parking so idle disconnects cleanly.
                self.client = None;
                self.connected_at = None;
                let mut dormant = self.dormant.lock().unwrap_or_else(PoisonError::into_inner);
                match self.rx.try_recv() {
                    Ok(msg) => {
                        drop(dormant);
                        if !self.handle(msg) {
                            return;
                        }
                        self.tick();
                        continue;
                    }
                    Err(TryRecvError::Disconnected) => return,
                    Err(TryRecvError::Empty) => {
                        *dormant = Some(self.rx);
                        return;
                    }
                }
            }
            let message = match self.next_wake() {
                Some(at) => self
                    .rx
                    .recv_timeout(at.saturating_duration_since(Instant::now())),
                None => self.rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match message {
                Ok(msg) => {
                    if !self.handle(msg) {
                        return;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    self.clear();
                    return;
                }
            }
            self.tick();
        }
    }

    fn next_wake(&self) -> Option<Instant> {
        if self.is_idle() {
            return self.idle_since.map(|since| since + IDLE_EXIT);
        }
        let clear = self.paused_since.map(|since| since + PAUSED_CLEAR_AFTER);
        if self.client.is_none() {
            let reconnect = self.wanted.as_ref().map(|_| self.reconnect_at);
            return reconnect.into_iter().chain(clear).min();
        }
        let send = self.send_at.map(|at| at.max(self.rate_limit_free_at()));
        let heartbeat = self.shown.as_ref().map(|_| self.last_contact + HEARTBEAT);
        send.into_iter().chain(clear).chain(heartbeat).min()
    }

    fn tick(&mut self) {
        let now = Instant::now();
        if self
            .paused_since
            .is_some_and(|since| now >= since + PAUSED_CLEAR_AFTER)
        {
            // Drop stale paused presence too so idle exit runs even while disconnected.
            self.wanted = None;
            self.send_at = None;
            self.clear();
        }
        if self.client.is_none() {
            if self.wanted.is_none() {
                self.send_at = None;
            } else if now >= self.reconnect_at {
                self.connect(now);
            }
        }
        if self.client.is_some() {
            self.reset_backoff_if_stable(now);
            if self.send_at.is_some_and(|at| now >= at) && now >= self.rate_limit_free_at() {
                self.sync(now);
            }
            if self.shown.is_some() && now >= self.last_contact + HEARTBEAT {
                self.command(Ipc::ping);
            }
        }
        if self.is_idle() {
            self.idle_since.get_or_insert(now);
        } else {
            self.idle_since = None;
        }
    }

    fn rate_limit_free_at(&self) -> Instant {
        match self.recent_sends.front() {
            Some(&oldest) if self.recent_sends.len() >= RATE_LIMIT_COUNT => {
                oldest + RATE_LIMIT_WINDOW
            }
            _ => Instant::now(),
        }
    }

    fn connect(&mut self, now: Instant) {
        match Ipc::connect(DISCORD_CLIENT_ID) {
            Ok(client) => {
                log::debug!("connected to Discord");
                self.client = Some(client);
                self.connected_at = Some(now);
                self.shown = None;
                self.send_at = Some(now);
            }
            Err(e) => {
                log::debug!("Discord unavailable, retrying in {:?}: {e}", self.backoff);
                self.schedule_reconnect(now);
            }
        }
    }

    fn reset_backoff_if_stable(&mut self, now: Instant) {
        if self
            .connected_at
            .is_some_and(|at| now.saturating_duration_since(at) >= STABLE_CONNECTION)
        {
            self.backoff = RECONNECT_MIN;
        }
    }

    fn schedule_reconnect(&mut self, now: Instant) {
        self.reset_backoff_if_stable(now);
        self.client = None;
        self.connected_at = None;
        self.shown = None;
        self.reconnect_at = now + self.backoff;
        self.backoff = (self.backoff * 2).min(RECONNECT_MAX);
    }

    fn sync(&mut self, now: Instant) {
        self.send_at = None;
        let Some(wanted) = &self.wanted else {
            self.clear();
            return;
        };
        if self
            .shown
            .as_ref()
            .is_some_and(|shown| shown.looks_like(wanted))
        {
            return;
        }
        let wanted = wanted.clone();

        while self
            .recent_sends
            .front()
            .is_some_and(|&sent| now >= sent + RATE_LIMIT_WINDOW)
        {
            self.recent_sends.pop_front();
        }
        self.recent_sends.push_back(now);

        let accepted = self.command(|client| client.set_activity(Some(&wanted.activity())));
        if accepted {
            match wanted.span {
                Some((start, end)) => log::debug!(
                    "activity: {} at {}s of {}s",
                    wanted.title,
                    (unix_millis() - start) / 1000,
                    (end - start) / 1000
                ),
                None if wanted.paused => log::debug!("activity: {} (paused)", wanted.title),
                None => log::debug!("activity: {} (no timestamps)", wanted.title),
            }
        }
        if wanted.paused {
            self.paused_since.get_or_insert(now);
        } else {
            self.paused_since = None;
        }
        self.shown = accepted.then_some(wanted);
    }

    fn clear(&mut self) {
        self.paused_since = None;
        if self.shown.take().is_some() {
            self.command(|client| client.set_activity(None));
        }
    }

    /// Sends one command and drains Discord's reply. Returns whether Discord
    /// accepted it; a broken connection schedules a reconnect.
    fn command(&mut self, send: impl FnOnce(&mut Ipc) -> std::io::Result<(u32, Value)>) -> bool {
        let Some(client) = self.client.as_mut() else {
            return false;
        };
        let reply = send(client);
        let now = Instant::now();
        self.last_contact = now;
        match reply {
            Ok((OP_CLOSE, body)) => {
                log::warn!("Discord closed the connection: {body}");
                self.schedule_reconnect(now);
                false
            }
            Ok((_, body)) if body["evt"] == EVENT_ERROR => {
                log::warn!("Discord rejected the activity: {}", body["data"]);
                false
            }
            Ok(_) => true,
            Err(e) => {
                log::debug!("lost connection to Discord: {e}");
                self.schedule_reconnect(now);
                false
            }
        }
    }
}

pub struct PresenceHandle {
    tx: Sender<Message>,
    dormant: Arc<Mutex<Option<Receiver<Message>>>>,
}

impl PresenceHandle {
    // Parks the receiver on this handle so the worker thread only spawns when an activity is sent.
    pub fn spawn() -> std::io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        Ok(Self {
            tx,
            dormant: Arc::new(Mutex::new(Some(rx))),
        })
    }

    /// Asks the worker to clear the activity, waiting briefly so the clear
    /// reaches Discord before the process exits.
    pub fn shutdown(&self) {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        let mut dormant = self.dormant.lock().unwrap_or_else(PoisonError::into_inner);
        if self.tx.send(Message::Shutdown(ack_tx)).is_err() {
            return;
        }
        if let Some(rx) = dormant.take() {
            drop(rx);
            return;
        }
        drop(dormant);
        let _ = ack_rx.recv_timeout(SHUTDOWN_TIMEOUT);
    }

    /// Shows `track` with `options`, or clears on `None`, hidden, or invalid input.
    pub fn update_with(&self, track: Option<Track>, options: Options) {
        let update = match track
            .map(|t| t.validate_with(options, unix_millis()))
            .transpose()
        {
            Ok(update) => update.flatten(),
            Err(reason) => {
                log::debug!("cleared presence on invalid update: {reason}");
                None
            }
        };
        let wants_worker = update.is_some();
        let to_spawn = {
            let mut dormant = self.dormant.lock().unwrap_or_else(PoisonError::into_inner);
            // Only fails once the worker has shut down during exit.
            if self.tx.send(Message::Update(update)).is_err() {
                return;
            }
            if let Some(rx) = dormant.as_mut() {
                // Drain queued clears while dormant and only spawn a worker for a live activity.
                let mut latest = None;
                loop {
                    match rx.try_recv() {
                        Ok(msg) => latest = Some(msg),
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => {
                            *dormant = None;
                            return;
                        }
                    }
                }
                if wants_worker {
                    latest.and_then(|msg| dormant.take().map(|rx| (rx, msg)))
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some((rx, first)) = to_spawn {
            let dormant = Arc::clone(&self.dormant);
            let handoff = Arc::new(Mutex::new(Some(rx)));
            let worker_handoff = Arc::clone(&handoff);
            if let Err(e) = thread::Builder::new()
                .name("discord-presence".into())
                .stack_size(WORKER_STACK_BYTES)
                .spawn(move || {
                    let Some(rx) = worker_handoff
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .take()
                    else {
                        return;
                    };
                    Worker::with_dormant(rx, dormant).run(first);
                })
            {
                log::warn!("could not start Discord presence worker: {e}");
                let recovered = handoff
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                if let Some(rx) = recovered {
                    let mut slot = self.dormant.lock().unwrap_or_else(PoisonError::into_inner);
                    let mut shut_down = false;
                    while let Ok(msg) = rx.try_recv() {
                        if let Message::Shutdown(ack) = msg {
                            let _ = ack.send(());
                            shut_down = true;
                        }
                    }
                    if !shut_down && slot.is_none() {
                        *slot = Some(rx);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
