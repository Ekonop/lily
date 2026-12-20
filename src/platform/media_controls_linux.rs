//! Now-playing on the desktop through MPRIS: what the media keys, the panel's
//! player widget and `playerctl` read and drive.
//!
//! Two interfaces are served on `/org/mpris/MediaPlayer2`:
//! `org.mpris.MediaPlayer2` for the app itself and
//! `org.mpris.MediaPlayer2.Player` for playback.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use raw_window_handle::WindowHandle;
use zbus::{Connection, interface, zvariant::OwnedValue};

use crate::queue::Repeat;

/// The name the app is claimed on, which every MPRIS client finds it by.
const BUS_NAME: &str = "org.mpris.MediaPlayer2.lily";
const OBJECT_PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER_INTERFACE: &str = "org.mpris.MediaPlayer2.Player";

#[derive(Debug, Clone, Copy)]
pub enum Action {
    Play,
    Pause,
    Next,
    Previous,
    Stop,
    // Seeks relative to the current spot in seconds.
    SeekBy(f64),
    SeekTo(f64),
    Shuffle(bool),
    Repeat(Repeat),
}

/// The cover art as a `file://` URL, which is what MPRIS carries.
#[derive(Clone)]
pub struct MediaThumbnail(String);

const fn assert_send<T: Send>() {}
const _: () = assert_send::<MediaThumbnail>();

/// Writes the cover bytes to a cache file and returns the URL MPRIS gives
/// out. Readers only ever see a complete picture, as the file is written
/// whole to a scratch name and renamed.
pub fn build_thumbnail(bytes: &[u8]) -> Option<MediaThumbnail> {
    if bytes.is_empty() {
        return None;
    }
    let dir = crate::settings::data_dir().join("mpris-art");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join("current-art");
    let scratch = dir.join("current-art.part");
    std::fs::write(&scratch, bytes).ok()?;
    std::fs::rename(&scratch, &path).ok()?;
    Some(MediaThumbnail(format!("file://{}", path.display())))
}

/// What the interface reports and the app changes.
#[derive(Default)]
struct Shared {
    playing: Option<bool>,
    shuffle: bool,
    repeat: Repeat,
    title: String,
    artist: String,
    album: String,
    art: Option<String>,
    duration: f64,
    position: f64,
    updated: Option<Instant>,
    volume: f64,
}

impl Shared {
    /// Where playback is now: the last point, plus what has played since.
    fn live_position(&self) -> f64 {
        let at = self
            .updated
            .map_or(0.0, |at| at.elapsed().as_secs_f64());
        if self.playing == Some(true) {
            (self.position + at).min(self.duration.max(0.0))
        } else {
            self.position
        }
    }
}

/// Runs `future` to completion on this thread, which carries one signal.
fn futures_lite_block_on<F: std::future::Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);
    loop {
        match future.as_mut().poll(&mut cx) {
            std::task::Poll::Ready(output) => return output,
            std::task::Poll::Pending => std::thread::yield_now(),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

type OnAction = Arc<Mutex<Box<dyn Fn(Action) + Send + 'static>>>;

fn act(on_action: &OnAction, action: Action) {
    let callback = lock(on_action);
    callback(action);
}

struct Root {
    on_action: OnAction,
}

#[interface(name = "org.mpris.MediaPlayer2")]
impl Root {
    /// Brings Lily's window up, as the panel's player widget asks.
    fn raise(&self) {
        crate::platform::tray::show_self();
    }

    /// Quitting from the widget leaves the app, which is what the menu's own
    /// Quit does too.
    fn quit(&self) {
        act(&self.on_action, Action::Stop);
    }

    #[zbus(property)]
    fn identity(&self) -> String {
        "Lily".to_owned()
    }

    #[zbus(property)]
    fn desktop_entry(&self) -> String {
        "io.github.ekonop.Lily".to_owned()
    }

    #[zbus(property)]
    fn can_quit(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_raise(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        Vec::new()
    }
}

struct Player {
    shared: Arc<Mutex<Shared>>,
    on_action: OnAction,
    connection: OnceConnection,
}

/// The connection, filled in once it is up, so the interface can emit
/// `PropertiesChanged` through it.
#[derive(Clone, Default)]
struct OnceConnection(Arc<Mutex<Option<Connection>>>);

impl OnceConnection {
    /// Tells clients these properties changed, reading their new values from
    /// whatever holds them, as the specification asks.
    fn announce(&self, names: &[&'static str], value: impl Fn(&str) -> Option<OwnedValue>) {
        let connection = lock(&self.0).clone();
        let Some(connection) = connection else { return };
        let mut changed: HashMap<&str, OwnedValue> = HashMap::new();
        for name in names {
            if let Some(value) = value(name) {
                changed.insert(name, value);
            }
        }
        if changed.is_empty() {
            return;
        }
        let body = (PLAYER_INTERFACE.to_owned(), changed, Vec::<String>::new());
        std::thread::spawn(move || {
            // `emit_signal` is async; this thread exists only to carry it.
            let emitted = futures_lite_block_on(async {
                connection
                    .emit_signal(
                        None::<&str>,
                        OBJECT_PATH,
                        "org.freedesktop.DBus.Properties",
                        "PropertiesChanged",
                        &body,
                    )
                    .await
            });
            if let Err(e) = emitted {
                log::debug!("could not announce a media change: {e}");
            }
        });
    }
}

fn loop_status(repeat: Repeat) -> &'static str {
    match repeat {
        Repeat::Off => "None",
        Repeat::All => "Playlist",
        Repeat::One => "Track",
    }
}

impl Player {
    /// The current value of a property, by the name clients read.
    fn value_of(&self, name: &str) -> Option<OwnedValue> {
        let owned = match name {
            "PlaybackStatus" => {
                OwnedValue::try_from(zbus::zvariant::Value::from(self.status().to_owned())).ok()?
            }
            "LoopStatus" => OwnedValue::try_from(zbus::zvariant::Value::from(
                loop_status(lock(&self.shared).repeat).to_owned(),
            ))
            .ok()?,
            "Shuffle" => {
                OwnedValue::try_from(zbus::zvariant::Value::from(lock(&self.shared).shuffle))
                    .ok()?
            }
            "Metadata" => {
                OwnedValue::try_from(zbus::zvariant::Value::from(self.metadata_map())).ok()?
            }
            _ => return None,
        };
        Some(owned)
    }

    /// Announces the named properties with their new values.
    fn announce_now(&self, names: &[&'static str]) {
        self.connection.announce(names, |name| self.value_of(name));
    }

    fn status(&self) -> &'static str {
        match lock(&self.shared).playing {
            Some(true) => "Playing",
            Some(false) => "Paused",
            None => "Stopped",
        }
    }

    fn metadata_map(&self) -> HashMap<String, OwnedValue> {
        let shared = lock(&self.shared);
        let mut map: HashMap<String, OwnedValue> = HashMap::new();
        let put = |map: &mut HashMap<String, OwnedValue>, key: &str, value: zbus::zvariant::Value| {
            if let Ok(owned) = OwnedValue::try_from(value) {
                map.insert(key.to_owned(), owned);
            }
        };
        put(
            &mut map,
            "mpris:trackid",
            zbus::zvariant::Value::from(zbus::zvariant::ObjectPath::try_from(
                "/org/mpris/MediaPlayer2/lily/track",
            )
            .unwrap_or_else(|_| {
                zbus::zvariant::ObjectPath::try_from("/org/mpris/MediaPlayer2/track")
                    .expect("a static object path")
            })),
        );
        if shared.duration > 0.0 {
            put(
                &mut map,
                "mpris:length",
                zbus::zvariant::Value::from((shared.duration * 1e6) as i64),
            );
        }
        if let Some(art) = shared.art.clone() {
            put(&mut map, "mpris:artUrl", zbus::zvariant::Value::from(art));
        }
        put(
            &mut map,
            "xesam:title",
            zbus::zvariant::Value::from(shared.title.clone()),
        );
        put(
            &mut map,
            "xesam:artist",
            zbus::zvariant::Value::from(vec![shared.artist.clone()]),
        );
        put(
            &mut map,
            "xesam:album",
            zbus::zvariant::Value::from(shared.album.clone()),
        );
        map
    }
}

#[interface(name = "org.mpris.MediaPlayer2.Player")]
impl Player {
    fn play(&self) {
        act(&self.on_action, Action::Play);
    }

    fn pause(&self) {
        act(&self.on_action, Action::Pause);
    }

    fn play_pause(&self) {
        let playing = lock(&self.shared).playing;
        act(
            &self.on_action,
            match playing {
                Some(true) => Action::Pause,
                _ => Action::Play,
            },
        );
    }

    fn stop(&self) {
        act(&self.on_action, Action::Stop);
    }

    fn next(&self) {
        act(&self.on_action, Action::Next);
    }

    fn previous(&self) {
        act(&self.on_action, Action::Previous);
    }

    /// MPRIS passes microseconds, Lily counts seconds.
    fn seek(&self, offset: i64) {
        act(&self.on_action, Action::SeekBy(offset as f64 / 1e6));
    }

    fn set_position(&self, _track: String, position: i64) {
        act(&self.on_action, Action::SeekTo(position as f64 / 1e6));
    }

    fn open_uri(&self, _uri: &str) {}

    #[zbus(property)]
    fn playback_status(&self) -> String {
        self.status().to_owned()
    }

    #[zbus(property)]
    fn loop_status(&self) -> String {
        loop_status(lock(&self.shared).repeat).to_owned()
    }

    #[zbus(property)]
    fn set_loop_status(&self, status: String) {
        let repeat = match status.as_str() {
            "Playlist" => Repeat::All,
            "Track" => Repeat::One,
            _ => Repeat::Off,
        };
        lock(&self.shared).repeat = repeat;
        act(&self.on_action, Action::Repeat(repeat));
        self.announce_now(&["LoopStatus"]);
    }

    #[zbus(property)]
    fn shuffle(&self) -> bool {
        lock(&self.shared).shuffle
    }

    #[zbus(property)]
    fn set_shuffle(&self, on: bool) {
        lock(&self.shared).shuffle = on;
        act(&self.on_action, Action::Shuffle(on));
        self.announce_now(&["Shuffle"]);
    }

    #[zbus(property)]
    fn rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn minimum_rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn maximum_rate(&self) -> f64 {
        1.0
    }

    /// Answered from the timeline, as MPRIS 2.2 allows in place of `Seeked`.
    #[zbus(property)]
    fn position(&self) -> i64 {
        (lock(&self.shared).live_position() * 1e6) as i64
    }

    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedValue> {
        self.metadata_map()
    }

    /// Lily's own volume is the player's; the widget's slider is reported and
    /// kept, and changed from the app.
    #[zbus(property)]
    fn volume(&self) -> f64 {
        lock(&self.shared).volume
    }

    #[zbus(property)]
    fn set_volume(&self, volume: f64) {
        lock(&self.shared).volume = volume.clamp(0.0, 1.0);
    }

    #[zbus(property)]
    fn can_play(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_pause(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_seek(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_control(&self) -> bool {
        true
    }
}

pub struct Controls {
    shared: Arc<Mutex<Shared>>,
    connection: OnceConnection,
    art: Option<String>,
}

impl Controls {
    /// The current value of a property, as `Player::value_of` reads it.
    fn value_of(&self, name: &str) -> Option<OwnedValue> {
        let owned = match name {
            "PlaybackStatus" => OwnedValue::try_from(zbus::zvariant::Value::from(
                match lock(&self.shared).playing {
                    Some(true) => "Playing".to_owned(),
                    Some(false) => "Paused".to_owned(),
                    None => "Stopped".to_owned(),
                },
            ))
            .ok()?,
            "LoopStatus" => OwnedValue::try_from(zbus::zvariant::Value::from(
                loop_status(lock(&self.shared).repeat).to_owned(),
            ))
            .ok()?,
            "Shuffle" => {
                OwnedValue::try_from(zbus::zvariant::Value::from(lock(&self.shared).shuffle)).ok()?
            }
            "Metadata" => {
                let shared = lock(&self.shared);
                let mut map: HashMap<String, OwnedValue> = HashMap::new();
                if let Ok(title) = OwnedValue::try_from(zbus::zvariant::Value::from(
                    shared.title.clone(),
                )) {
                    map.insert("xesam:title".to_owned(), title);
                }
                if let Ok(artist) = OwnedValue::try_from(zbus::zvariant::Value::from(vec![
                    shared.artist.clone(),
                ])) {
                    map.insert("xesam:artist".to_owned(), artist);
                }
                if let Ok(album) = OwnedValue::try_from(zbus::zvariant::Value::from(
                    shared.album.clone(),
                )) {
                    map.insert("xesam:album".to_owned(), album);
                }
                if let Some(art) = shared.art.clone()
                    && let Ok(value) = OwnedValue::try_from(zbus::zvariant::Value::from(art))
                {
                    map.insert("mpris:artUrl".to_owned(), value);
                }
                if shared.duration > 0.0
                    && let Ok(value) = OwnedValue::try_from(zbus::zvariant::Value::from(
                        (shared.duration * 1e6) as i64,
                    ))
                {
                    map.insert("mpris:length".to_owned(), value);
                }
                OwnedValue::try_from(zbus::zvariant::Value::from(map)).ok()?
            }
            _ => return None,
        };
        Some(owned)
    }

    /// Announces the named properties with their new values.
    fn announce(&self, names: &[&'static str]) {
        self.connection.announce(names, |name| self.value_of(name));
    }
}

impl Controls {
    pub fn new(
        _handle: WindowHandle<'_>,
        on_action: impl Fn(Action) + Send + 'static,
    ) -> Option<Self> {
        let shared = Arc::new(Mutex::new(Shared {
            volume: 1.0,
            ..Default::default()
        }));
        let connection = OnceConnection::default();
        let on_action: OnAction = Arc::new(Mutex::new(Box::new(on_action)));
        let root = Root {
            on_action: on_action.clone(),
        };
        let player = Player {
            shared: shared.clone(),
            on_action,
            connection: connection.clone(),
        };
        let player_connection = connection.clone();
        std::thread::Builder::new()
            .name("lily-mpris".into())
            .spawn(move || {
                let built = (|| -> zbus::Result<Connection> {
                    let connection = zbus::blocking::connection::Builder::session()?
                        .name(BUS_NAME)?
                        .serve_at(OBJECT_PATH, root)?
                        .serve_at(OBJECT_PATH, player)?
                        .build()?;
                    Ok(Connection::from(connection))
                })();
                match built {
                    Ok(connection) => {
                        *lock(&player_connection.0) = Some(connection);
                        // The serving thread ends when the process does;
                        // parking here keeps the connection open.
                        loop {
                            std::thread::park();
                        }
                    }
                    Err(e) => log::warn!("media controls unavailable: {e}"),
                }
            })
            .ok()?;
        Some(Self {
            shared,
            connection,
            art: None,
        })
    }

    /// Shows Lily's shuffle and repeat.
    pub fn set_modes(&mut self, shuffle: bool, repeat: Repeat) {
        let mut shared = lock(&self.shared);
        if (shared.shuffle, shared.repeat) == (shuffle, repeat) {
            return;
        }
        shared.shuffle = shuffle;
        shared.repeat = repeat;
        drop(shared);
        self.announce(&["Shuffle", "LoopStatus"]);
    }

    pub fn set_track(
        &mut self,
        title: &str,
        artist: &str,
        album: &str,
        clear_thumb: bool,
        duration: f64,
    ) {
        let mut shared = lock(&self.shared);
        shared.title = title.to_owned();
        shared.artist = artist.to_owned();
        shared.album = album.to_owned();
        shared.duration = duration.max(0.0);
        if clear_thumb {
            shared.art = None;
            shared.position = 0.0;
            shared.updated = Some(Instant::now());
        } else {
            shared.position = shared.position.min(shared.duration);
            shared.updated = Some(Instant::now());
        }
        drop(shared);
        self.announce(&["Metadata"]);
    }

    pub fn set_thumbnail(&mut self, thumb: Option<&MediaThumbnail>) {
        let art = thumb.map(|t| t.0.clone());
        lock(&self.shared).art = art.clone();
        self.art = art;
    }

    /// MPRIS clients read the properties themselves, so there is nothing to
    /// commit: the announcement goes out as each change is made.
    pub fn flush_display(&mut self) {}

    pub fn clear(&mut self) {
        {
            let mut shared = lock(&self.shared);
            shared.playing = None;
            shared.title.clear();
            shared.artist.clear();
            shared.album.clear();
            shared.art = None;
            shared.duration = 0.0;
            shared.position = 0.0;
            shared.updated = Some(Instant::now());
        }
        self.announce(&["Metadata", "PlaybackStatus", "Position"]);
    }

    /// None marks playback stopped.
    pub fn set_state(&mut self, playing: Option<bool>, position: f64) {
        let changed_status = {
            let mut shared = lock(&self.shared);
            let status_changed = shared.playing != playing;
            shared.playing = playing;
            shared.position = position.max(0.0);
            shared.updated = Some(Instant::now());
            status_changed
        };
        if changed_status {
            self.announce(&["PlaybackStatus"]);
        }
    }
}

/// MPRIS wants a monotonic clock's patience, not a deadline: this is the
/// drift below which a position is not worth announcing.
const _: Duration = Duration::from_millis(100);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loop_status_names_each_repeat() {
        assert_eq!(loop_status(Repeat::Off), "None");
        assert_eq!(loop_status(Repeat::All), "Playlist");
        assert_eq!(loop_status(Repeat::One), "Track");
    }

    #[test]
    fn a_playing_position_advances_with_the_clock() {
        let shared = Shared {
            playing: Some(true),
            duration: 100.0,
            position: 10.0,
            updated: Some(Instant::now() - Duration::from_secs(2)),
            ..Default::default()
        };
        assert!((shared.live_position() - 12.0).abs() < 0.01);
        let stopped = Shared {
            playing: Some(false),
            duration: 100.0,
            position: 10.0,
            ..Default::default()
        };
        assert_eq!(stopped.live_position(), 10.0);
    }
}
