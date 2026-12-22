use std::{
    collections::{HashMap, HashSet, hash_map::RandomState},
    hash::{BuildHasher, Hasher},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};

use crate::{
    i18n::tr,
    platform::hotkeys::{self, Command, Hotkey, Hotkeys},
};

mod account;
pub mod automix;
mod backup;
mod blocked;
mod episodes;
mod files;
mod history;
mod library_artists;
mod local_library;
pub mod local_matches;
mod lyrics_picks;
mod pages;
mod pins;
mod radar;
mod replay;
mod searches;
mod session;
mod song_versions;
mod versions;

pub use account::{
    SavedFeed, account_check_due, fresh_saved_home, load_client_version, load_home_for,
    load_library, load_visitor, remove_account_data, remove_visitor, save_account_checked,
    save_client_version, save_home_for, save_library, save_visitor, time_left,
};
pub use automix::AutomixMemory;
pub use backup::{BackupData, BackupSection, ParsedBackup};
pub use blocked::{
    Blocked, BlockedSongs, ExplicitFilter, HiddenCard, HiddenListenAgain, Listed,
    leave_out_matching,
};
pub use episodes::Episodes;
pub use files::{
    AUTOMIX_SAVES, EPISODES_SAVES, HISTORY_SAVES, LIBRARY_ARTISTS_SAVES, LISTENS_SAVES,
    LOCAL_LIBRARY_SAVES, LOCAL_MATCHES_SAVES, LOCALE_SAVES, LYRICS_PICKS_SAVES, ReadJsonError,
    SCROBBLES_SAVES, SEGMENTS_SAVES, SESSION_SAVES, SETTINGS_SAVES, SONG_VERSIONS_SAVES, Saves,
    VERSIONS_SAVES, data_dir, etag_is_valid, move_data_dir, partial, prune, prune_count, read_etag,
    remove_old_cookie, set_data_dir, size, touch, try_read_json_within, write_atomic,
    write_atomic_parts, write_etag, write_json_pretty,
};
pub(crate) use files::{
    SaveHold, read_json, read_json_within, read_or_set_aside, save_json, try_write_json_gz,
};
pub use history::History;
pub use library_artists::LibraryArtistsDisk;
pub use local_library::{LocalLibrary, LocalPlaylist};
pub use lyrics_picks::{LyricsPicks, MAX_TENTHS, Pick};
pub use pages::{
    cached_header_thumbnail, keeps_page, kept_alike, load_page_with_age, page_is_fresh,
    page_ticket, page_ttl, pages_dir, remove_pages, save_page, sweep_pages, worth_saving,
};
pub use pins::Pins;
pub use radar::Radar;
pub use replay::{
    BingeTrackScope, Daypart, EraKind, EraPhase, ListeningEra, Milestones, OpeningPrecision,
    PersonaEvidence, PersonaKind, Plays, Replay, ReplayArtist, ReplayStorySlide, ReplayYearStory,
    Summary, local_offset_at, oldest_kept_date,
};
#[cfg(test)]
pub use replay::{MilestoneSong, MilestoneYear};
pub use searches::Searches;
pub use session::{Session, SessionCache, SessionSave};
pub use song_versions::SongVersionsCache;
pub use versions::Versions;

fn settings_path() -> PathBuf {
    data_dir().join("settings.json")
}

static KEEP_SETTINGS_FILE: files::SaveHold = files::SaveHold::new();

// Raw top-level JSON fields kept unparsed so each setting streams straight from its slice.
pub type Fields = HashMap<String, Box<RawValue>>;

const SETTINGS_MAX: u64 = 16 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WindowGeometry {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub maximized: bool,
}

/// How much of a stream to ask for. Low and Normal cap the bitrate, for
/// metered connections; High takes the best YouTube offers, which is 256
/// kbps when signed in with Premium. Ordered worst first.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "lowercase")]
pub enum Quality {
    Low,
    Normal,
    #[default]
    High,
}

impl Quality {
    pub fn index(self) -> i32 {
        self as i32
    }

    pub fn from_index(i: i32) -> Self {
        match i {
            0 => Quality::Low,
            1 => Quality::Normal,
            _ => Quality::High,
        }
    }

    /// The highest bitrate wanted, in kbps, or `None` for the best there
    /// is. YouTube's Opus streams come at about 50, 70 and 130 kbps.
    pub fn max_kbps(self) -> Option<u64> {
        match self {
            Quality::Low => Some(64),
            Quality::Normal => Some(192),
            Quality::High => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Look {
    Dark,
    Light,
    #[default]
    Black,
    /// Light or Black as Windows' app mode is.
    System,
}

impl Look {
    pub fn index(self) -> i32 {
        self as i32
    }

    pub fn from_index(i: i32) -> Self {
        match i {
            1 => Look::Light,
            2 => Look::Black,
            3 => Look::System,
            _ => Look::Dark,
        }
    }

    /// The look drawn, never System.
    pub fn shown(self) -> Look {
        self.resolve(crate::platform::apps_light)
    }

    /// Asks `system_light` only for System, so other looks cost nothing.
    fn resolve(self, system_light: impl FnOnce() -> bool) -> Look {
        match self {
            Look::System if system_light() => Look::Light,
            Look::System => Look::Black,
            look => look,
        }
    }
}

/// The orchid of Lily's icon.
pub const LILY: u32 = 0xd65db1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Accent {
    #[default]
    Lily,
    Red,
    Orange,
    Green,
    Teal,
    Blue,
    Purple,
    Pink,
    Artwork,
    Windows,
}

impl Accent {
    /// In the order the Settings dialog offers them, which is their index.
    pub const ALL: [Self; 10] = [
        Accent::Lily,
        Accent::Red,
        Accent::Orange,
        Accent::Green,
        Accent::Teal,
        Accent::Blue,
        Accent::Purple,
        Accent::Pink,
        Accent::Artwork,
        Accent::Windows,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Accent::Lily => "Lily",
            Accent::Red => tr!("Red"),
            Accent::Orange => tr!("Orange"),
            Accent::Green => tr!("Green"),
            Accent::Teal => tr!("Teal"),
            Accent::Blue => tr!("Blue"),
            Accent::Purple => tr!("Purple"),
            Accent::Pink => tr!("Pink"),
            Accent::Artwork => tr!("From the artwork"),
            Accent::Windows => tr!("Windows"),
        }
    }

    /// The colour as `0xRRGGBB`, or `None` for the artwork's, which changes
    /// with the song. Windows' is read afresh each time, so it follows changes.
    pub fn rgb(self) -> Option<u32> {
        match self {
            Accent::Lily => Some(LILY),
            Accent::Red => Some(0xff0033),
            Accent::Orange => Some(0xff6a13),
            Accent::Green => Some(0x1db954),
            Accent::Teal => Some(0x00a89d),
            Accent::Blue => Some(0x3d7bff),
            Accent::Purple => Some(0x9b5cff),
            Accent::Pink => Some(0xf0458f),
            Accent::Artwork => None,
            Accent::Windows => Some(crate::platform::accent_colour().unwrap_or(LILY)),
        }
    }

    pub fn index(self) -> i32 {
        self as i32
    }

    pub fn from_index(i: i32) -> Self {
        usize::try_from(i)
            .ok()
            .and_then(|i| Self::ALL.get(i).copied())
            .unwrap_or_default()
    }
}

/// The crossfade lengths Settings offers, in seconds.
pub const CROSSFADE_SECS: [f32; 9] = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 8.0, 10.0, 12.0];
/// Two seconds either way, in tenths, for every song's lyrics.
pub const MAX_LYRICS_OFFSET: i8 = 20;

/// The audio cache's sizes Settings offers, in MB of a million bytes.
pub const AUDIO_CACHE_MB: [u32; 7] = [20, 40, 100, 250, 500, 1000, 2000];
/// About a hundred songs.
pub const DEFAULT_AUDIO_CACHE_MB: u32 = 500;

/// Radios' longest songs Settings offers, in minutes, 0 for any.
pub const RADIO_MINUTES: [u32; 5] = [0, 5, 8, 10, 15];

/// How long a play must be heard to count, as Settings offers, in seconds.
pub const PLAY_COUNT_SECS: [u32; 3] = [10, 30, 60];
const DEFAULT_PLAY_COUNT_SECS: u32 = 30;
/// Shares of a song, in percent, that Settings offers to count as a scrobble.
// Never under half: Last.fm and ListenBrainz count a play at half the song or four minutes.
pub const SCROBBLE_PERCENTS: [u32; 3] = [50, 75, 90];
const DEFAULT_SCROBBLE_PERCENT: u32 = 50;

/// One of those sizes in bytes.
pub const fn mb_bytes(mb: u32) -> u64 {
    mb as u64 * 1_000_000
}

// Deserializes Settings directly from raw JSON field slices with zero Value round-trips.
fn deserialize_fields<'de, I>(entries: I) -> Result<Settings, serde_json::Error>
where
    I: IntoIterator<Item = (&'de str, &'de str)>,
{
    struct RawMap<I>(I);

    struct RawAccess<'de, I> {
        iter: I,
        value: Option<&'de str>,
    }

    impl<'de, I> serde::de::MapAccess<'de> for RawAccess<'de, I>
    where
        I: Iterator<Item = (&'de str, &'de str)>,
    {
        type Error = serde_json::Error;

        fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, Self::Error>
        where
            K: serde::de::DeserializeSeed<'de>,
        {
            match self.iter.next() {
                Some((k, v)) => {
                    self.value = Some(v);
                    seed.deserialize(serde::de::value::BorrowedStrDeserializer::new(k))
                        .map(Some)
                }
                None => Ok(None),
            }
        }

        fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value, Self::Error>
        where
            V: serde::de::DeserializeSeed<'de>,
        {
            let raw = self
                .value
                .take()
                .ok_or_else(|| serde::de::Error::custom("value requested before key"))?;
            let mut de = serde_json::Deserializer::from_str(raw);
            let val = seed.deserialize(&mut de)?;
            de.end()?;
            Ok(val)
        }
    }

    impl<'de, I> serde::Deserializer<'de> for RawMap<I>
    where
        I: Iterator<Item = (&'de str, &'de str)>,
    {
        type Error = serde_json::Error;

        fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
        where
            V: serde::de::Visitor<'de>,
        {
            visitor.visit_map(RawAccess {
                iter: self.0,
                value: None,
            })
        }

        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
            bytes byte_buf option unit unit_struct newtype_struct seq tuple
            tuple_struct map struct enum identifier ignored_any
        }
    }

    Settings::deserialize(RawMap(entries.into_iter()))
}

// Streams a JSON array one raw element at a time so bad entries drop alone.
pub(super) fn read_seq_each<'de, T, D>(
    deserializer: D,
    on_item: impl FnMut(T),
) -> Result<(), D::Error>
where
    T: serde::de::DeserializeOwned,
    D: serde::Deserializer<'de>,
{
    struct EachVisitor<T, F>(std::marker::PhantomData<T>, F);

    impl<'de, T, F> serde::de::Visitor<'de> for EachVisitor<T, F>
    where
        T: serde::de::DeserializeOwned,
        F: FnMut(T),
    {
        type Value = ();

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a sequence")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(mut self, mut seq: A) -> Result<(), A::Error> {
            while let Some(raw) = seq.next_element::<Box<serde_json::value::RawValue>>()? {
                if let Ok(item) = serde_json::from_str::<T>(raw.get()) {
                    (self.1)(item);
                }
            }
            Ok(())
        }
    }

    deserializer.deserialize_seq(EachVisitor(std::marker::PhantomData, on_item))
}

// Streams a JSON array into a Vec while skipping entries that fail to decode.
pub(super) fn deserialize_each_vec<'de, T, D>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    T: serde::de::DeserializeOwned,
    D: serde::Deserializer<'de>,
{
    let mut out = Vec::new();
    read_seq_each(deserializer, |item| out.push(item))?;
    Ok(out)
}

/// Decodes `T` from a JSON object only: a derived struct also takes an
/// array, which would read a bad backup section as empty.
pub(super) fn deserialize_object<'de, T, D>(deserializer: D) -> Result<T, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    struct ObjectVisitor<T>(std::marker::PhantomData<T>);

    impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for ObjectVisitor<T> {
        type Value = T;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an object")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
            T::deserialize(serde::de::value::MapAccessDeserializer::new(map))
        }
    }

    deserializer.deserialize_map(ObjectVisitor(std::marker::PhantomData))
}

// Streams a JSON object one raw value at a time so bad entries drop alone.
pub(super) fn read_map_each<'de, T, D>(
    deserializer: D,
    on_entry: impl FnMut(String, T),
) -> Result<(), D::Error>
where
    T: serde::de::DeserializeOwned,
    D: serde::Deserializer<'de>,
{
    struct MapEachVisitor<T, F>(std::marker::PhantomData<T>, F);

    impl<'de, T, F> serde::de::Visitor<'de> for MapEachVisitor<T, F>
    where
        T: serde::de::DeserializeOwned,
        F: FnMut(String, T),
    {
        type Value = ();

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a map")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(mut self, mut map: A) -> Result<(), A::Error> {
            while let Some((key, raw)) =
                map.next_entry::<String, Box<serde_json::value::RawValue>>()?
            {
                if let Ok(val) = serde_json::from_str::<T>(raw.get()) {
                    (self.1)(key, val);
                }
            }
            Ok(())
        }
    }

    deserializer.deserialize_map(MapEachVisitor(std::marker::PhantomData, on_entry))
}

/// Trimmed name, or `None` when nothing is left.
pub(super) fn trimmed_name(name: &str) -> Option<String> {
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// Unique RFC 4122 UUID v4 string without pulling in a uuid crate.
pub(super) fn new_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let r1 = RandomState::new().build_hasher().finish();
    let r2 = RandomState::new().build_hasher().finish();
    let mut sha = Sha256::new();
    sha.update(r1.to_le_bytes());
    sha.update(r2.to_le_bytes());
    sha.update(nanos.to_le_bytes());
    sha.update(seq.to_le_bytes());
    sha.update(std::process::id().to_le_bytes());
    let hash = sha.finalize();
    let mut b = [0u8; 16];
    b.copy_from_slice(&hash[..16]);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0],
        b[1],
        b[2],
        b[3],
        b[4],
        b[5],
        b[6],
        b[7],
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    )
}

/// How Library draws its lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum LibraryLayout {
    #[default]
    Grid,
    Compact,
    List,
}

impl LibraryLayout {
    pub fn index(self) -> i32 {
        self as i32
    }

    pub fn from_index(i: i32) -> Self {
        match i {
            1 => Self::Compact,
            2 => Self::List,
            _ => Self::Grid,
        }
    }
}

/// Whose new releases Explore shows: everyone's or your artists' from Release Radar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum NewReleases {
    #[default]
    Everyone,
    #[serde(alias = "yourArtists")]
    YourArtists,
}

impl NewReleases {
    pub fn index(self) -> i32 {
        self as i32
    }

    pub fn from_index(i: i32) -> Self {
        match i {
            1 => Self::YourArtists,
            _ => Self::Everyone,
        }
    }
}

/// Where each lyric line shows its translation, in the order the pill cycles them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum LyricsTranslation {
    #[default]
    Off,
    Under,
    Only,
}

impl LyricsTranslation {
    pub fn is_on(self) -> bool {
        self != Self::Off
    }

    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::Under,
            Self::Under => Self::Only,
            Self::Only => Self::Off,
        }
    }
}

/// Which line Discord shows next to "Listening to" in the member list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum DiscordDisplay {
    #[default]
    Song,
    Artist,
    App,
}

impl DiscordDisplay {
    pub fn index(self) -> i32 {
        self as i32
    }

    pub fn from_index(i: i32) -> Self {
        match i {
            1 => Self::Artist,
            2 => Self::App,
            _ => Self::Song,
        }
    }
}

/// Where Lily asks Windows to keep the display awake during playback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum KeepScreenOn {
    #[default]
    Never,
    Player,
    Lyrics,
    Both,
}

impl KeepScreenOn {
    pub fn index(self) -> i32 {
        self as i32
    }

    pub fn from_index(i: i32) -> Self {
        match i {
            1 => Self::Player,
            2 => Self::Lyrics,
            3 => Self::Both,
            _ => Self::Never,
        }
    }
}

/// The sidebar page Lily opens on at launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StartPage {
    #[default]
    Home,
    Explore,
    Library,
    History,
    Downloads,
    #[serde(alias = "local")]
    LocalFiles,
}

impl StartPage {
    pub const ALL: [Self; 6] = [
        Self::Home,
        Self::Explore,
        Self::Library,
        Self::History,
        Self::Downloads,
        Self::LocalFiles,
    ];

    pub fn index(self) -> i32 {
        self as i32
    }

    pub fn from_index(i: i32) -> Self {
        usize::try_from(i)
            .ok()
            .and_then(|i| Self::ALL.get(i).copied())
            .unwrap_or_default()
    }

    pub fn route(self) -> crate::api::Route {
        match self {
            Self::Home => crate::api::Route::Home,
            Self::Explore => crate::api::Route::Explore,
            Self::Library => crate::api::Route::Library,
            Self::History => crate::api::Route::History,
            Self::Downloads => crate::api::Route::Downloads,
            Self::LocalFiles => crate::api::Route::LocalFiles,
        }
    }
}

/// Playlists and albums whose song order is kept; the oldest go past it.
const KEPT_LIST_SORTS: usize = 100;

/// A playlist's or album's song order, when not YouTube's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListSort {
    pub id: String,
    pub by: crate::api::LibrarySort,
    #[serde(default)]
    pub reversed: bool,
}

/// Drops unsupported orders to Added so a view's sort menu and rows agree;
/// `None` when that leaves the default, unreversed order.
pub fn clamp_list_sort(
    (by, reversed): (crate::api::LibrarySort, bool),
    allowed: &[crate::api::LibrarySort],
) -> Option<(crate::api::LibrarySort, bool)> {
    let by = if allowed.contains(&by) {
        by
    } else {
        crate::api::LibrarySort::Added
    };
    (by != crate::api::LibrarySort::Added || reversed).then_some((by, reversed))
}

/// Library playlists grouped locally, since YouTube Music has no folders.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlaylistFolder {
    pub id: String,
    pub name: String,
    /// First filed first.
    pub playlists: Vec<crate::api::Card>,
}

impl<'de> Deserialize<'de> for PlaylistFolder {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            id: String,
            name: String,
            #[serde(default, deserialize_with = "deserialize_each_vec")]
            playlists: Vec<crate::api::Card>,
        }
        let raw = Raw::deserialize(deserializer)?;
        let id = raw.id.trim().to_owned();
        if id.is_empty() {
            return Err(serde::de::Error::custom("empty folder id"));
        }
        let name =
            trimmed_name(&raw.name).ok_or_else(|| serde::de::Error::custom("empty folder name"))?;
        Ok(Self {
            id,
            name,
            playlists: raw.playlists,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub volume: f32,
    pub muted: bool,
    #[serde(deserialize_with = "level_or_bool")]
    pub normalise: crate::audio::Normalise,
    pub discord: bool,
    pub discord_display: DiscordDisplay,
    pub discord_show_paused: bool,
    pub discord_show_button: bool,
    pub discord_hide_episodes: bool,
    pub autoplay: bool,
    /// Skips songs already waiting in the queue; Play next moves a waiting copy up.
    pub avoid_queue_duplicates: bool,
    /// A clicked song plays next without replacing the rest of the queue.
    pub tap_keeps_queue: bool,
    /// Radios and autoplay leave out longer songs; 0 for no limit.
    #[serde(deserialize_with = "radio_minutes")]
    pub radio_max_minutes: u32,
    /// Radios and autoplay leave out videos.
    pub radio_songs_only: bool,
    /// Report songs played to the signed-in account's YouTube history.
    pub youtube_history: bool,
    /// Plays go to neither this PC's history nor YouTube's; scrobbling
    /// carries on.
    pub history_paused: bool,
    /// Seconds a song must be heard, or half a shorter one, before its play
    /// reaches Listen again.
    #[serde(deserialize_with = "play_counts_after")]
    pub play_counts_after: u32,
    /// Share of a song, in percent, that must play before it's scrobbled.
    #[serde(deserialize_with = "scrobble_percent")]
    pub scrobble_percent: u32,
    /// Likes and unlikes go to Last.fm too when it's connected.
    pub lastfm_love: bool,
    pub rating_buttons: bool,
    /// The scrubber's end shows the time left rather than the length.
    pub show_time_left: bool,
    /// Songs the account disliked are left out of the queue unless picked.
    pub skip_disliked: bool,
    pub shuffle: bool,
    /// Shuffle with recommended tracks mixed in; a kind of shuffle, so it
    /// goes off with it.
    pub smart_shuffle: bool,
    pub repeat: i32,
    pub sidebar_collapsed: bool,
    pub quality: Quality,
    /// In place of `quality` while Windows says the connection is metered;
    /// none for the same.
    pub metered_quality: Option<Quality>,
    /// The signed-in account has been served Premium formats, so songs
    /// without them, such as music videos, never mark it as not Premium.
    pub premium_account: bool,
    /// The signed-in account was taken as without Premium, so songs start
    /// on the free stream at once while a background check confirms it.
    pub no_premium: bool,
    pub crossfade: bool,
    pub crossfade_secs: f32,
    pub crossfade_curve: crate::audio::FadeCurve,
    /// Blends tracks by their sound, in place of the crossfade.
    pub automix: bool,
    /// A song chosen while another plays fades in over a moment, rather than cutting.
    pub fade_on_skip: bool,
    /// Pauses as the device playing is unplugged, rather than carrying on
    /// through the default.
    pub pause_on_unplug: bool,
    /// Plays the last session's track from where it was as Lily opens.
    pub resume_on_open: bool,
    /// Playback speed, keeping the pitch.
    pub speed: f32,
    /// How much of the songs played lately is kept to play again offline.
    #[serde(deserialize_with = "audio_cache_size")]
    pub audio_cache_mb: u32,
    /// Closing the window leaves the app playing in the tray.
    pub close_to_tray: bool,
    /// System-wide shortcuts, kept by command name as virtual key and `MOD_*` flags.
    #[serde(serialize_with = "write_hotkeys", deserialize_with = "read_hotkeys")]
    pub hotkeys: Hotkeys,
    /// A silent toast names each new song while Lily is out of sight.
    pub song_notifications: bool,
    pub check_updates: bool,
    /// Downloads a found update in the background and installs it on quit.
    pub auto_download_updates: bool,
    /// The version that last ran, so the first run after an update shows its notes.
    pub last_version: String,
    pub equaliser: bool,
    /// Each band's gain in dB, kept while the equaliser is off.
    #[serde(deserialize_with = "equaliser_gains")]
    pub equaliser_gains: crate::audio::eq::Gains,
    /// The user's own presets, oldest first, offered after the built-in ones.
    #[serde(deserialize_with = "eq_presets")]
    pub equaliser_presets: Vec<EqPreset>,
    /// AutoEq's corrections by output device, oldest first; this PC's own.
    #[serde(deserialize_with = "headphones")]
    pub headphones: Vec<Headphones>,
    #[serde(deserialize_with = "level_or_bool")]
    pub crossfeed: crate::audio::Crossfeed,
    /// Spreads the highs further out to each side, keeping the bass centred.
    pub widen: bool,
    pub mono: bool,
    /// From -1, the left side alone, to 1, the right.
    pub balance: f32,
    pub reverb: crate::audio::Reverb,
    /// How much of the reverb's space is heard, 0 to 1, with 0.5 its own level.
    pub reverb_mix: f32,
    pub look: Look,
    pub accent: Accent,
    /// A language of `i18n::CODES` or "en", or empty to follow Windows; read
    /// at startup.
    pub language: String,
    /// YouTube Music `hl` language override; `None` follows the app language.
    #[serde(deserialize_with = "content_language_code")]
    pub content_language: Option<String>,
    /// YouTube Music `gl` region override; `None` follows Windows' region.
    #[serde(deserialize_with = "content_region_code")]
    pub content_region: Option<String>,
    /// Library's albums by artist rather than as YouTube Music sorts them.
    pub albums_by_artist: bool,
    /// Per-section Library sort orders; defaults to `Added` when absent.
    #[serde(deserialize_with = "library_sorts")]
    pub library_sorts: HashMap<crate::api::LibraryList, crate::api::LibrarySort>,
    /// Which Library lists are flipped upside down.
    #[serde(deserialize_with = "library_reversed")]
    pub library_reversed: HashSet<crate::api::LibraryList>,
    /// Song orders of playlists and albums by ID, latest first, at most `KEPT_LIST_SORTS`.
    #[serde(deserialize_with = "list_sorts")]
    pub list_sorts: Vec<ListSort>,
    pub library_layout: LibraryLayout,
    /// Shown at launch unless a launch link picks another page.
    pub start_page: StartPage,
    /// Keeps the display awake while music plays in the chosen view.
    pub keep_screen_on: KeepScreenOn,
    pub new_releases: NewReleases,
    /// Local playlist folders in Library, first created first.
    #[serde(deserialize_with = "playlist_folders")]
    pub folders: Vec<PlaylistFolder>,
    /// Hides podcast shows and episodes across Home, Library and search.
    pub hides_podcasts: bool,
    /// Shows the mood and activity filter chips at the top of Home.
    pub shows_home_chips: bool,
    /// Shows listed oldest-first by playlist ID; others list newest-first.
    #[serde(deserialize_with = "string_set")]
    pub oldest_first_shows: HashSet<String>,
    /// Hides listened episodes on podcast show pages.
    pub hides_listened: bool,
    /// The full player plays the song's Spotify Canvas or its album's Apple
    /// Music motion cover, where there is one.
    pub animated_art: bool,
    /// Legacy mirror of `lyrics_translation` for older versions, which read
    /// this bool; kept in sync on load and on change.
    pub lyrics_translations: bool,
    /// How translated lyrics show: off, under each line, or replacing it.
    #[serde(deserialize_with = "level_or_bool")]
    pub lyrics_translation: LyricsTranslation,
    /// Likewise their romanisation.
    pub lyrics_romanisation: bool,
    /// Tenths of a second every song's lyrics move later, on top of its own
    /// timing; earlier below zero.
    pub lyrics_offset: i8,
    /// Fills starred-out words from another lyrics site with matching lines.
    pub fill_censored_lyrics: bool,
    /// Trims leading and trailing silence from tracks.
    pub skip_silence: bool,
    /// SponsorBlock categories skipped in music videos and podcast episodes.
    #[serde(deserialize_with = "sponsor_block_categories")]
    pub sponsor_block: HashSet<crate::sponsorblock::SegmentCategory>,
    pub window: Option<WindowGeometry>,
    /// Where the mini player was last put, in physical pixels.
    pub mini_position: Option<(i32, i32)>,
    /// Where the user's own music is, shown under Local files.
    pub local_folders: Vec<PathBuf>,
    /// A song the folders hold as a FLAC file plays from it, in place of YouTube's.
    pub own_flacs: bool,
    /// The output device chosen, or `None` to follow Windows' default.
    pub output_device: Option<OutputDevice>,
    /// The signed-in account's picture, shown at once on the next start.
    pub account_photo: Option<String>,
    /// Songs, albums, playlists and artists pinned to Library, first pinned
    /// first, for every account on this PC; its playlists lead the sidebar.
    pub pinned: Pins,
    /// Artists whose songs play only when chosen, for every account on this
    /// PC; YouTube is never told.
    pub blocked_artists: Blocked,
    /// Artists Block AI music lets through, from the list and YouTube's label
    /// both; never over a block by hand.
    pub spared_artists: Blocked,
    /// Individual songs that play only when chosen, never sent to YouTube.
    pub blocked_songs: BlockedSongs,
    /// Cards left out of Home's Listen again until put back in Settings.
    pub hidden_from_listen_again: HiddenListenAgain,
    /// Leaves out songs YouTube Music labels AI and the artists a community
    /// list names as making AI music.
    pub block_ai: bool,
    /// Lossless FLAC from Monochrome, a third-party service, when it has a copy.
    pub lossless: bool,
    /// Explicit track handling: off, skip in queues, or hide from pages too.
    pub explicit_filter: ExplicitFilter,
    /// The command palette's last picks as "action:id", newest first.
    pub palette_recent: Vec<String>,
}

/// Older versions kept some levels as on or off; `From<bool>` says what each meant.
fn level_or_bool<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + From<bool>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Stored<T> {
        Old(bool),
        Level(T),
    }
    Ok(match Stored::deserialize(d)? {
        Stored::Old(on) => on.into(),
        Stored::Level(level) => level,
    })
}

impl From<bool> for crate::audio::Normalise {
    fn from(on: bool) -> Self {
        if on { Self::Normal } else { Self::Off }
    }
}

impl From<bool> for crate::audio::Crossfeed {
    fn from(on: bool) -> Self {
        if on { Self::Medium } else { Self::Off }
    }
}

impl From<bool> for LyricsTranslation {
    fn from(on: bool) -> Self {
        if on { Self::Under } else { Self::Off }
    }
}

fn content_language_code<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<String>, D::Error> {
    let code = Option::<String>::deserialize(d)?;
    if let Some(ref c) = code
        && !crate::i18n::is_valid_content_language(c)
    {
        return Err(serde::de::Error::custom("unsupported content language"));
    }
    Ok(code)
}

fn content_region_code<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let code = Option::<String>::deserialize(d)?;
    if let Some(ref c) = code
        && !crate::i18n::is_valid_content_region(c)
    {
        return Err(serde::de::Error::custom("unsupported content region"));
    }
    Ok(code)
}

/// Drops unknown lists or sorts not offered on their list, keeping the rest.
fn library_sorts<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<HashMap<crate::api::LibraryList, crate::api::LibrarySort>, D::Error> {
    let mut kept = HashMap::new();
    read_map_each::<crate::api::LibrarySort, _>(d, |list_raw, sort| {
        let key_de = serde::de::value::StrDeserializer::<serde::de::value::Error>::new(&list_raw);
        let Ok(list) = crate::api::LibraryList::deserialize(key_de) else {
            return;
        };
        if list.sorts().contains(&sort) {
            kept.insert(list, sort);
        }
    })?;
    Ok(kept)
}

// Unknown Library lists from newer builds drop only themselves.
fn library_reversed<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<HashSet<crate::api::LibraryList>, D::Error> {
    let mut out = HashSet::new();
    read_seq_each(d, |list| {
        out.insert(list);
    })?;
    Ok(out)
}

/// Drops orders lists don't offer and repeated IDs, keeping the latest `KEPT_LIST_SORTS`.
fn list_sorts<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<ListSort>, D::Error> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    read_seq_each::<ListSort, _>(d, |sort| {
        if out.len() < KEPT_LIST_SORTS
            && crate::api::LIST_SORTS.contains(&sort.by)
            && seen.insert(sort.id.clone())
        {
            out.push(sort);
        }
    })?;
    Ok(out)
}

/// Each folder read on its own, dropping duplicate IDs and unreadable entries.
fn playlist_folders<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Vec<PlaylistFolder>, D::Error> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    read_seq_each::<PlaylistFolder, _>(d, |folder| {
        if seen.insert(folder.id.clone()) {
            out.push(folder);
        }
    })?;
    Ok(out)
}

fn string_set<'de, D: serde::Deserializer<'de>>(d: D) -> Result<HashSet<String>, D::Error> {
    let mut out = HashSet::new();
    read_seq_each::<String, _>(d, |s| {
        if !s.is_empty() {
            out.insert(s);
        }
    })?;
    Ok(out)
}

/// Unknown SponsorBlock categories from newer builds drop only themselves.
fn sponsor_block_categories<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<HashSet<crate::sponsorblock::SegmentCategory>, D::Error> {
    let mut out = HashSet::new();
    read_seq_each(d, |cat| {
        out.insert(cat);
    })?;
    Ok(out)
}

fn write_hotkeys<S: serde::Serializer>(keys: &Hotkeys, s: S) -> Result<S::Ok, S::Error> {
    s.collect_map(
        Command::ALL
            .iter()
            .zip(keys)
            .filter(|(_, key)| key.is_set()),
    )
}

/// Unknown commands, keys that won't register and a second claim on the same keys drop alone.
fn read_hotkeys<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Hotkeys, D::Error> {
    let mut keys = Hotkeys::default();
    read_map_each::<Hotkey, _>(d, |name, key| {
        let name = serde::de::value::StrDeserializer::<serde::de::value::Error>::new(&name);
        if let Ok(command) = Command::deserialize(name)
            && key.valid()
            && hotkeys::clash(&keys, command, key).is_none()
        {
            keys[command as usize] = key;
        }
    })?;
    Ok(keys)
}

/// A size Settings doesn't offer, as from a hand edit, is the default.
fn audio_cache_size<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    let mb = u32::deserialize(d)?;
    Ok(if AUDIO_CACHE_MB.contains(&mb) {
        mb
    } else {
        DEFAULT_AUDIO_CACHE_MB
    })
}

/// A length Settings doesn't offer is no limit.
fn radio_minutes<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    let minutes = u32::deserialize(d)?;
    Ok(if RADIO_MINUTES.contains(&minutes) {
        minutes
    } else {
        0
    })
}

/// A delay Settings doesn't offer is the default.
fn play_counts_after<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    let secs = u32::deserialize(d)?;
    Ok(if PLAY_COUNT_SECS.contains(&secs) {
        secs
    } else {
        DEFAULT_PLAY_COUNT_SECS
    })
}

/// Fails on a share Settings doesn't offer, so the field falls back alone.
fn scrobble_percent<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    let percent = u32::deserialize(d)?;
    if !SCROBBLE_PERCENTS.contains(&percent) {
        return Err(serde::de::Error::custom("unsupported scrobble percent"));
    }
    Ok(percent)
}

/// Older versions had six bands; interpolate in log-frequency onto ten whole-dB sliders.
fn equaliser_gains<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<crate::audio::eq::Gains, D::Error> {
    use crate::audio::eq::BANDS;
    const OLD: [f64; 6] = [60.0, 150.0, 400.0, 1_000.0, 2_400.0, 15_000.0];
    let mut gains = Vec::<f32>::deserialize(d)?;
    // Clamp first so extreme backup floats never overflow during interpolation.
    for db in &mut gains {
        *db = clamp_db(*db);
    }
    if let Ok(gains) = gains.as_slice().try_into() {
        return Ok(gains);
    }
    let old: [f32; 6] = gains.as_slice().try_into().map_err(|_| {
        serde::de::Error::invalid_length(gains.len(), &"ten gains, or six from older versions")
    })?;
    Ok(BANDS.map(|hz| {
        let db = match OLD.partition_point(|&c| c <= hz) {
            0 => old[0],
            6 => old[5],
            i => {
                let t = ((hz / OLD[i - 1]).ln() / (OLD[i] / OLD[i - 1]).ln()) as f32;
                old[i - 1] + (old[i] - old[i - 1]) * t
            }
        };
        // Adding 0 turns a rounded -0 into 0.
        db.round() + 0.0
    }))
}

/// A gain within the sliders' range; a non-finite one is flat.
fn clamp_db(db: f32) -> f32 {
    use crate::audio::eq::MAX_DB;
    if db.is_finite() {
        db.clamp(-MAX_DB, MAX_DB)
    } else {
        0.0
    }
}

/// So the preset menu stays short.
pub const MAX_EQ_PRESETS: usize = 20;
/// In characters, so a name fits the preset button.
const MAX_EQ_PRESET_NAME: usize = 40;

/// Equaliser gains saved under a name of the user's own.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EqPreset {
    pub name: String,
    pub gains: crate::audio::eq::Gains,
}

/// A preset's name as kept: trimmed, bounded, `None` if empty.
fn preset_name(name: &str) -> Option<String> {
    let name: String = name.trim().chars().take(MAX_EQ_PRESET_NAME).collect();
    let name = name.trim_end();
    (!name.is_empty()).then(|| name.to_owned())
}

/// Each preset read on its own, so one that won't loses only itself.
fn eq_presets<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<EqPreset>, D::Error> {
    let mut out = Vec::new();
    read_seq_each::<EqPreset, _>(d, |preset| {
        if out.len() < MAX_EQ_PRESETS
            && let Some(name) = preset_name(&preset.name)
        {
            out.push(EqPreset { name, ..preset });
        }
    })?;
    Ok(out)
}

/// Devices kept a correction, the oldest dropped past it.
const MAX_HEADPHONES: usize = 20;

/// AutoEq's correction for one output device.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Headphones {
    /// The device's cpal ID.
    pub device: String,
    /// The AutoEq model shown.
    pub name: String,
    pub gains: crate::audio::eq::Gains,
    pub on: bool,
}

/// Far longer than a cpal ID.
const MAX_DEVICE_ID: usize = 512;

/// Each correction read on its own, keeping the newest for each device.
fn headphones<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<Headphones>, D::Error> {
    let mut valid = Vec::new();
    read_seq_each::<Headphones, _>(d, |fix| {
        if fix.name.len() <= crate::autoeq::MAX_NAME && fix.device.len() <= MAX_DEVICE_ID {
            valid.push(fix);
        }
    })?;
    let mut kept: Vec<Headphones> = Vec::new();
    for fix in valid.into_iter().rev() {
        if kept.len() == MAX_HEADPHONES {
            break;
        }
        if !kept.iter().any(|k| k.device == fix.device) {
            kept.push(fix);
        }
    }
    kept.reverse();
    Ok(kept)
}

/// An output device by cpal's ID, with its name for while it is unplugged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputDevice {
    pub id: String,
    pub name: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            volume: 0.8,
            muted: false,
            normalise: crate::audio::Normalise::Normal,
            discord: true,
            discord_display: DiscordDisplay::Song,
            discord_show_paused: true,
            discord_show_button: true,
            discord_hide_episodes: false,
            autoplay: true,
            avoid_queue_duplicates: false,
            tap_keeps_queue: false,
            radio_max_minutes: 0,
            radio_songs_only: false,
            youtube_history: true,
            history_paused: false,
            play_counts_after: DEFAULT_PLAY_COUNT_SECS,
            scrobble_percent: DEFAULT_SCROBBLE_PERCENT,
            lastfm_love: false,
            rating_buttons: true,
            show_time_left: false,
            skip_disliked: true,
            shuffle: false,
            smart_shuffle: false,
            repeat: 0,
            sidebar_collapsed: false,
            quality: Quality::High,
            metered_quality: None,
            premium_account: false,
            no_premium: false,
            crossfade: false,
            // Long enough to blend two songs, short enough to keep most of an ending.
            crossfade_secs: 6.0,
            crossfade_curve: crate::audio::FadeCurve::EqualPower,
            automix: false,
            fade_on_skip: false,
            pause_on_unplug: true,
            resume_on_open: false,
            speed: 1.0,
            audio_cache_mb: DEFAULT_AUDIO_CACHE_MB,
            close_to_tray: true,
            hotkeys: Hotkeys::default(),
            song_notifications: false,
            check_updates: true,
            auto_download_updates: true,
            last_version: String::new(),
            equaliser: false,
            equaliser_gains: Default::default(),
            equaliser_presets: Vec::new(),
            headphones: Vec::new(),
            crossfeed: crate::audio::Crossfeed::Off,
            widen: false,
            mono: false,
            balance: 0.0,
            reverb: crate::audio::Reverb::Off,
            reverb_mix: 0.5,
            look: Look::Black,
            accent: Accent::Lily,
            language: String::new(),
            content_language: None,
            content_region: None,
            albums_by_artist: false,
            library_sorts: HashMap::new(),
            library_reversed: HashSet::new(),
            list_sorts: Vec::new(),
            library_layout: LibraryLayout::Grid,
            start_page: StartPage::Home,
            keep_screen_on: KeepScreenOn::Never,
            new_releases: NewReleases::Everyone,
            folders: Vec::new(),
            hides_podcasts: false,
            shows_home_chips: true,
            oldest_first_shows: HashSet::new(),
            hides_listened: false,
            animated_art: false,
            lyrics_translations: false,
            lyrics_translation: LyricsTranslation::Off,
            lyrics_romanisation: false,
            lyrics_offset: 0,
            fill_censored_lyrics: true,
            skip_silence: false,
            sponsor_block: crate::sponsorblock::SegmentCategory::defaults(),
            window: None,
            mini_position: None,
            local_folders: Vec::new(),
            own_flacs: false,
            output_device: None,
            account_photo: None,
            pinned: Pins::default(),
            blocked_artists: Blocked::default(),
            spared_artists: Blocked::default(),
            blocked_songs: BlockedSongs::default(),
            hidden_from_listen_again: HiddenListenAgain::default(),
            block_ai: false,
            lossless: false,
            explicit_filter: ExplicitFilter::Off,
            palette_recent: Vec::new(),
        }
    }
}

impl Settings {
    pub fn load() -> Self {
        let read =
            files::read_or_set_aside::<Fields>(&settings_path(), SETTINGS_MAX, "settings.json");
        KEEP_SETTINGS_FILE.set(read.is_err());
        match read {
            Ok(file) => Self::from_fields(file),
            Err(e) => {
                log::warn!("settings.json could not be read ({e}); not saving over it");
                Self::default()
            }
        }
    }

    /// `load` without its side effects, for a helper process.
    pub fn peek() -> Self {
        Self::from_fields(files::read_json_within(&settings_path(), SETTINGS_MAX))
    }

    fn from_fields(file: Option<Fields>) -> Self {
        file.map_or_else(Self::default, |file| {
            Self::read(&file, None, &Fields::new())
        })
    }

    #[cfg(test)]
    fn parse(json: &[u8]) -> Self {
        match serde_json::from_slice::<Fields>(json) {
            Ok(file) => Self::read(&file, None, &Fields::new()),
            Err(_) => Self::default(),
        }
    }

    // Decodes each field independently so one bad setting falls back alone to `base` or default.
    fn read(file: &Fields, incoming: Option<&Fields>, base: &Fields) -> Self {
        let src = incoming.unwrap_or(file);
        let raw_bool = |map: &Fields, key: &str| -> Option<bool> {
            serde_json::from_str::<bool>(map.get(key)?.get()).ok()
        };
        // Check legacy migration flags right off the raw slices before decoding.
        let migrate_quality =
            !src.contains_key("quality") && raw_bool(src, "premium_audio") == Some(false);
        let migrate_albums =
            !src.contains_key("library_sorts") && raw_bool(src, "albums_by_artist") == Some(true);
        let migrate_lyrics = (!src.contains_key("lyrics_translation"))
            .then(|| raw_bool(src, "lyrics_translations"))
            .flatten();
        // Fast path decodes the whole map once; fallback checks each key solo in O(n).
        let mut settings = deserialize_fields(file.iter().map(|(k, v)| (k.as_str(), v.get())))
            .unwrap_or_else(|_| {
                let mut kept: Vec<(&str, &str)> = Vec::with_capacity(file.len());
                for (key, raw) in file {
                    if deserialize_fields([(key.as_str(), raw.get())]).is_ok() {
                        kept.push((key.as_str(), raw.get()));
                    } else {
                        log::warn!("setting {key} could not be read");
                        if let Some(fallback) = base.get(key) {
                            kept.push((key.as_str(), fallback.get()));
                        }
                    }
                }
                deserialize_fields(kept).unwrap_or_default()
            });
        if migrate_quality {
            settings.quality = Quality::Normal;
        }
        if migrate_albums {
            settings.library_sorts.insert(
                crate::api::LibraryList::Albums,
                crate::api::LibrarySort::Artist,
            );
        }
        match migrate_lyrics {
            Some(true) => settings.lyrics_translation = LyricsTranslation::Under,
            Some(false) => settings.lyrics_translation = LyricsTranslation::Off,
            None => {}
        }
        settings.lyrics_translations = settings.lyrics_translation.is_on();
        // The app divides by it, so it must agree with the player's.
        settings.speed = settings
            .speed
            .clamp(crate::audio::MIN_SPEED, crate::audio::MAX_SPEED);
        settings.balance = settings.balance.clamp(-1.0, 1.0);
        settings.reverb_mix = settings.reverb_mix.clamp(0.0, 1.0);
        // `equaliser_gains` is clamped as it is read; presets are read plainly.
        for preset in &mut settings.equaliser_presets {
            preset.gains = preset.gains.map(clamp_db);
        }
        settings.crossfade_secs = settings
            .crossfade_secs
            .clamp(CROSSFADE_SECS[0], CROSSFADE_SECS[CROSSFADE_SECS.len() - 1]);
        settings.lyrics_offset = settings
            .lyrics_offset
            .clamp(-MAX_LYRICS_OFFSET, MAX_LYRICS_OFFSET);
        settings
    }

    /// `backup` keeping this PC's own (folders, devices, window, account) and
    /// the player's state, so the song playing carries on.
    pub fn restoring(&self, mut backup: Settings) -> Settings {
        backup.volume = self.volume;
        backup.muted = self.muted;
        backup.shuffle = self.shuffle;
        backup.smart_shuffle = self.smart_shuffle;
        backup.repeat = self.repeat;
        backup.sidebar_collapsed = self.sidebar_collapsed;
        backup.premium_account = self.premium_account;
        backup.no_premium = self.no_premium;
        backup.window = self.window;
        backup.mini_position = self.mini_position;
        backup.local_folders.clone_from(&self.local_folders);
        backup.output_device.clone_from(&self.output_device);
        backup.headphones.clone_from(&self.headphones);
        backup.account_photo.clone_from(&self.account_photo);
        backup.last_version.clone_from(&self.last_version);
        backup.palette_recent.clone_from(&self.palette_recent);
        // The run's AI music list and labels, sparing whom the backup spares.
        backup
            .blocked_artists
            .carry_ai(&self.blocked_artists, &backup.spared_artists);
        backup
    }

    /// A backup's settings over these, read as `load` does; any it lacks or
    /// that won't read stay.
    pub fn with_backup(&self, fields: Fields) -> Settings {
        let base: Fields = serde_json::to_string(self)
            .ok()
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default();
        let mut file = base.clone();
        for (key, value) in &fields {
            let canonical = canonical_field(key);
            // keep native snake_case if a backup somehow carries both names
            if canonical != key && fields.contains_key(canonical) {
                continue;
            }
            file.insert(canonical.to_owned(), value.clone());
        }
        self.restoring(Self::read(&file, Some(&fields), &base))
    }

    /// True if `fields` names at least one key this version of Lily reads.
    pub(super) fn recognises_any(fields: &Fields) -> bool {
        if fields.is_empty() {
            return false;
        }
        let Ok(json) = serde_json::to_string(&Settings::default()) else {
            return false;
        };
        let Ok(known) = serde_json::from_str::<HashMap<String, serde::de::IgnoredAny>>(&json)
        else {
            return false;
        };
        fields
            .keys()
            .any(|key| known.contains_key(canonical_field(key)) || key == "premium_audio")
    }

    /// The YouTube language and region pages are asked in, as `ContentLocale` picks them.
    pub fn effective_locale(&self) -> (String, Option<String>) {
        let locale = crate::api::ContentLocale::new(
            self.content_language.clone(),
            self.content_region.clone(),
        );
        (locale.hl().to_owned(), locale.gl().map(str::to_owned))
    }

    pub fn library_sort(&self, list: crate::api::LibraryList) -> crate::api::LibrarySort {
        self.library_sorts.get(&list).copied().unwrap_or_default()
    }

    pub fn library_reversed(&self, list: crate::api::LibraryList) -> bool {
        self.library_reversed.contains(&list)
    }

    /// How playlist or album `id` orders its songs, and whether reversed.
    pub fn list_sort(&self, id: &str) -> (crate::api::LibrarySort, bool) {
        (self.list_sorts.iter().find(|s| s.id == id))
            .map(|s| (s.by, s.reversed))
            .unwrap_or_default()
    }

    /// Remembers `id`'s order first, forgetting the oldest past `KEPT_LIST_SORTS`;
    /// the default order is simply forgotten.
    pub fn set_list_sort(&mut self, id: &str, by: crate::api::LibrarySort, reversed: bool) {
        self.list_sorts.retain(|s| s.id != id);
        if by != crate::api::LibrarySort::Added || reversed {
            let id = id.to_owned();
            self.list_sorts.insert(0, ListSort { id, by, reversed });
            self.list_sorts.truncate(KEPT_LIST_SORTS);
        }
    }

    pub fn translates_lyrics(&self) -> bool {
        self.lyrics_translation.is_on()
    }

    /// Makes a folder named `name`, optionally moving `card` into it; `None` if `name` is empty.
    pub fn create_folder(
        &mut self,
        name: &str,
        card: Option<crate::api::Card>,
    ) -> Option<PlaylistFolder> {
        let name = trimmed_name(name)?;
        if let Some(ref card) = card {
            self.remove_from_folder(card.kind, &card.id);
        }
        let folder = PlaylistFolder {
            id: new_id(),
            name,
            playlists: card.into_iter().collect(),
        };
        self.folders.push(folder.clone());
        Some(folder)
    }

    /// Renames folder `id`, ignoring empty names; returns whether it changed.
    pub fn rename_folder(&mut self, id: &str, name: &str) -> bool {
        let Some(name) = trimmed_name(name) else {
            return false;
        };
        let Some(folder) = self.folders.iter_mut().find(|f| f.id == id) else {
            return false;
        };
        if folder.name == name {
            return false;
        }
        folder.name = name;
        true
    }

    /// Deletes folder `id`, sending its playlists back to Library.
    pub fn delete_folder(&mut self, id: &str) -> bool {
        let before = self.folders.len();
        self.folders.retain(|f| f.id != id);
        self.folders.len() != before
    }

    /// Moves `card` into folder `folder_id`, pulling it out of any other folder first.
    pub fn add_to_folder(&mut self, folder_id: &str, card: crate::api::Card) -> bool {
        if !self.folders.iter().any(|f| f.id == folder_id) {
            return false;
        }
        self.remove_from_folder(card.kind, &card.id);
        if let Some(folder) = self.folders.iter_mut().find(|f| f.id == folder_id) {
            folder.playlists.push(card);
        }
        true
    }

    /// Removes `card` from whichever folder holds it, returning whether it was filed.
    pub fn remove_from_folder(&mut self, kind: crate::api::CardKind, id: &str) -> bool {
        let mut removed = false;
        for folder in &mut self.folders {
            let before = folder.playlists.len();
            folder.playlists.retain(|c| c.kind != kind || c.id != id);
            removed |= folder.playlists.len() != before;
        }
        removed
    }

    /// The folder holding `(kind, id)`, if any.
    pub fn folder_of(&self, kind: crate::api::CardKind, id: &str) -> Option<&PlaylistFolder> {
        self.folders
            .iter()
            .find(|f| f.playlists.iter().any(|c| c.kind == kind && c.id == id))
    }

    /// Keeps a renamed playlist's title fresh inside its folder.
    pub fn retitle_in_folders(&mut self, playlist_id: &str, title: &str) {
        for folder in &mut self.folders {
            for card in &mut folder.playlists {
                if card.kind == crate::api::CardKind::Playlist && card.id == playlist_id {
                    card.title = title.to_owned();
                }
            }
        }
    }

    pub fn set_quality(&mut self, quality: Quality) {
        self.quality = quality;
    }

    /// The quality to ask for now, asking `metered` only should it matter.
    pub fn quality_now(&self, metered: impl FnOnce() -> bool) -> Quality {
        match self.metered_quality {
            Some(quality) if metered() => quality,
            _ => self.quality,
        }
    }

    /// The bands played through `device`: the user's while on, plus the
    /// device's correction while that is on, left for the equaliser to clamp.
    pub fn equaliser(&self, device: Option<&str>) -> Option<crate::audio::eq::Gains> {
        let own = self.equaliser.then_some(self.equaliser_gains);
        let Some(fix) = self.headphones(device).filter(|h| h.on) else {
            return own;
        };
        Some(own.map_or(fix.gains, |own| {
            std::array::from_fn(|band| own[band] + fix.gains[band])
        }))
    }

    pub fn headphones(&self, device: Option<&str>) -> Option<&Headphones> {
        let device = device?;
        self.headphones.iter().find(|h| h.device == device)
    }

    /// Replaces the device's correction, as the newest.
    pub fn save_headphones(&mut self, headphones: Headphones) {
        self.headphones.retain(|h| h.device != headphones.device);
        self.headphones.push(headphones);
        let over = self.headphones.len().saturating_sub(MAX_HEADPHONES);
        self.headphones.drain(..over);
    }

    /// The built-in presets, then the user's own, as the menu lists them.
    pub fn eq_presets(&self) -> impl Iterator<Item = (&str, &crate::audio::eq::Gains)> {
        (crate::audio::eq::PRESETS
            .iter()
            .map(|(name, gains)| (*name, gains)))
        .chain((self.equaliser_presets.iter()).map(|p| (p.name.as_str(), &p.gains)))
    }

    /// Saves the bands as `name`, over any preset of that name in any case;
    /// false for an empty name or, for a new one, a full list.
    pub fn save_eq_preset(&mut self, name: &str) -> bool {
        let Some(name) = preset_name(name) else {
            return false;
        };
        let preset = EqPreset {
            gains: self.equaliser_gains,
            name,
        };
        let key = preset.name.to_lowercase();
        let presets = &mut self.equaliser_presets;
        match presets.iter().position(|p| p.name.to_lowercase() == key) {
            Some(i) => presets[i] = preset,
            None if presets.len() < MAX_EQ_PRESETS => presets.push(preset),
            None => return false,
        }
        true
    }

    /// How a track moves into the next, as set; the caller keeps an album in
    /// order gapless.
    pub fn transition(&self) -> crate::audio::Transition {
        use crate::audio::Transition;
        if self.automix {
            Transition::Automix
        } else if self.crossfade {
            Transition::Crossfade(f64::from(self.crossfade_secs), self.crossfade_curve)
        } else {
            Transition::Gapless
        }
    }

    pub fn set_shuffle(&mut self, on: bool) {
        self.shuffle = on;
        if !on {
            self.smart_shuffle = false;
        }
    }

    /// `save` with a ticket taken on the UI thread, for a save run elsewhere.
    /// Returns whether it was saved.
    pub fn save_ticket(&self, ticket: u64) -> bool {
        SETTINGS_SAVES.save_with(ticket, || {
            let dir = data_dir();
            if !KEEP_SETTINGS_FILE.allows::<Fields>(
                &dir.join("settings.json"),
                SETTINGS_MAX,
                "settings.json",
            ) {
                return false;
            }
            self.write_settings_in(&dir)
        })
    }

    /// `save` for a backup the user chose to restore, which may replace a
    /// file the load couldn't read.
    pub fn save_restored(&self, ticket: u64) -> bool {
        self.save_restored_in(&KEEP_SETTINGS_FILE, &SETTINGS_SAVES, ticket, &data_dir())
    }

    fn save_restored_in(&self, hold: &SaveHold, saves: &Saves, ticket: u64, dir: &Path) -> bool {
        files::save_restored_with(hold, saves, ticket, || self.write_settings_in(dir))
    }

    fn write_settings_in(&self, dir: &Path) -> bool {
        if let Err(e) = std::fs::create_dir_all(dir) {
            log::warn!("could not save settings: {e}");
            return false;
        }
        // Pretty, as people open this file to look at it.
        write_json_pretty(&dir.join("settings.json"), self, "settings")
    }
}

/// Maps camelCase keys from other builds' backups to our names.
const FIELD_ALIASES: [(&str, &str); 8] = [
    ("scrobblePercent", "scrobble_percent"),
    ("lastFMLove", "lastfm_love"),
    ("avoidQueueDuplicates", "avoid_queue_duplicates"),
    ("tapKeepsQueue", "tap_keeps_queue"),
    ("startTab", "start_page"),
    ("keepScreenOn", "keep_screen_on"),
    ("libraryReversed", "library_reversed"),
    ("showsHomeChips", "shows_home_chips"),
];

fn canonical_field(key: &str) -> &str {
    FIELD_ALIASES
        .iter()
        .find_map(|&(alias, canonical)| (alias == key).then_some(canonical))
        .unwrap_or(key)
}

const PAGES_LOCALE_FILE: &str = "pages-locale.txt";

fn drop_locale_caches(artists_ticket: u64) {
    pages::remove_pages();
    account::remove_home();
    LIBRARY_ARTISTS_SAVES.save_with(artists_ticket, || {
        LibraryArtistsDisk::remove();
        true
    });
}

fn format_locale_stamp(hl: &str, gl: Option<&str>) -> String {
    format!("{hl}|{}\n", gl.unwrap_or(""))
}

fn write_locale_stamp(dir: &Path, wanted: &str) {
    let _ = std::fs::create_dir_all(dir);
    if let Err(e) = write_atomic(&dir.join(PAGES_LOCALE_FILE), wanted.as_bytes()) {
        log::warn!("could not save {PAGES_LOCALE_FILE}: {e}");
    }
}

/// Drops the caches kept in another YouTube language or region, then stamps
/// the new one; a crash before the stamp just drops them again next start.
pub fn drop_caches_if_locale_changed(hl: &str, gl: Option<&str>) {
    let ticket = LOCALE_SAVES.ticket();
    let artists_ticket = LIBRARY_ARTISTS_SAVES.ticket();
    LOCALE_SAVES.save_with(ticket, || {
        drop_caches_if_locale_changed_in(&data_dir(), hl, gl, || {
            drop_locale_caches(artists_ticket);
        });
        true
    });
}

/// Drops them whatever the stamp says, as the locale changes in Settings.
pub fn drop_caches_for_locale(ticket: u64, artists_ticket: u64, hl: &str, gl: Option<&str>) {
    drop_caches_for_locale_in(&LOCALE_SAVES, ticket, &data_dir(), hl, gl, || {
        drop_locale_caches(artists_ticket);
    });
}

fn drop_caches_if_locale_changed_in(
    dir: &Path,
    hl: &str,
    gl: Option<&str>,
    drop_caches: impl FnOnce(),
) {
    let stamp_path = dir.join(PAGES_LOCALE_FILE);
    let wanted = format_locale_stamp(hl, gl);
    let previous = std::fs::read_to_string(&stamp_path).ok();
    if previous.as_deref() == Some(wanted.as_str()) {
        return;
    }
    if previous.is_some() {
        drop_caches();
    }
    write_locale_stamp(dir, &wanted);
}

fn drop_caches_for_locale_in(
    saves: &Saves,
    ticket: u64,
    dir: &Path,
    hl: &str,
    gl: Option<&str>,
    drop_caches: impl FnOnce(),
) {
    saves.save_with(ticket, || {
        drop_caches();
        write_locale_stamp(dir, &format_locale_stamp(hl, gl));
        true
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unreadable_setting_resets_only_itself() {
        let settings = Settings::parse(
            br#"{"youtube_history": false, "accent": "Blue", "equaliser_gains": [1], "volume": 0.5}"#,
        );
        assert!(!settings.youtube_history, "the opt-out is kept");
        assert_eq!(settings.volume, 0.5);
        assert_eq!(settings.accent, Accent::Lily);
        assert_eq!(settings.equaliser_gains, [0.0; 10]);
        assert_eq!(Settings::parse(b"not json"), Settings::default());
    }

    #[test]
    fn six_old_equaliser_bands_carry_over_to_ten() {
        let old = Settings::parse(br#"{"equaliser_gains": [1, 2, 3, 4, 5, 6]}"#);
        let gains = old.equaliser_gains;
        // 31 Hz holds the old lowest, at 60 Hz; 62 Hz is just past it.
        // 250 Hz is about halfway, in octaves, from 150 to 400 Hz.
        assert_eq!(gains, [1.0, 1.0, 2.0, 3.0, 3.0, 4.0, 5.0, 5.0, 6.0, 6.0]);
        let bass = Settings::parse(br#"{"equaliser_gains": [6, 4, 1, 0, 0, 0]}"#);
        assert_eq!(bass.equaliser_gains, crate::audio::eq::PRESETS[1].1);
        let ten = Settings::parse(br#"{"equaliser_gains": [1, 2, 3, 4, 5, 6, 7, 8, 9, 10]}"#);
        assert_eq!(ten.equaliser_gains[9], 10.0);
    }

    #[test]
    fn saves_and_replaces_presets_by_name() {
        let mut settings = Settings::default();
        settings.equaliser_gains[0] = 6.0;
        assert!(settings.save_eq_preset(" Car "));
        assert!(
            !settings.save_eq_preset("  "),
            "an empty name saves nothing"
        );
        settings.equaliser_gains[0] = 3.0;
        assert!(settings.save_eq_preset("car"));
        assert_eq!(
            settings.equaliser_presets,
            [EqPreset {
                name: "car".into(),
                gains: settings.equaliser_gains
            }]
        );
        let (name, _) = settings.eq_presets().last().unwrap();
        assert_eq!(name, "car", "after the built-in ones");
        assert!(settings.save_eq_preset(&"x".repeat(99)));
        assert_eq!(settings.equaliser_presets[1].name.len(), MAX_EQ_PRESET_NAME);
    }

    #[test]
    fn refuses_a_new_preset_once_full() {
        let mut settings = Settings::default();
        assert!((0..MAX_EQ_PRESETS).all(|n| settings.save_eq_preset(&n.to_string())));
        assert!(!settings.save_eq_preset("One more"));
        assert!(
            settings.save_eq_preset("0"),
            "a full list still takes a replacement"
        );
        assert_eq!(settings.equaliser_presets.len(), MAX_EQ_PRESETS);
    }

    #[test]
    fn reads_only_whole_presets() {
        let settings = Settings::parse(
            br#"{"equaliser_presets": [{"name": " Car ", "gains": [99, 0, 0, 0, 0, 0, 0, 0, 0, 0]},
                {"name": " ", "gains": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0]},
                {"name": "Short", "gains": [1, 2]}, {"name": 4}], "volume": 0.5}"#,
        );
        assert_eq!(settings.equaliser_presets.len(), 1);
        assert_eq!(settings.equaliser_presets[0].name, "Car");
        assert_eq!(
            settings.equaliser_presets[0].gains[0],
            crate::audio::eq::MAX_DB
        );
        assert_eq!(settings.volume, 0.5);
        assert!(Settings::parse(b"{}").equaliser_presets.is_empty());
    }

    fn buds(device: &str) -> Headphones {
        Headphones {
            device: device.into(),
            name: "Buds".into(),
            gains: [6.0, 0.0, -4.0, 0.0, 0.0, 0.0, 0.0, 0.0, 7.0, -12.0],
            on: true,
        }
    }

    #[test]
    fn adds_the_correction_on_its_device_alone() {
        let mut settings = Settings {
            equaliser_gains: [3.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 8.0, -2.0],
            ..Default::default()
        };
        settings.save_headphones(buds("buds"));
        assert_eq!(settings.equaliser(Some("speakers")), None, "as before");
        assert_eq!(settings.equaliser(None), None);
        assert_eq!(
            settings.equaliser(Some("buds")),
            Some(buds("buds").gains),
            "alone with the equaliser off"
        );
        settings.equaliser = true;
        assert_eq!(
            settings.equaliser(Some("buds")),
            Some([9.0, 0.0, -4.0, 0.0, 0.0, 0.0, 0.0, 0.0, 15.0, -14.0]),
            "the equaliser clamps the sum"
        );
        settings.headphones[0].on = false;
        assert_eq!(
            settings.equaliser(Some("buds")),
            Some(settings.equaliser_gains)
        );
    }

    #[test]
    fn keeps_one_correction_per_device_and_the_newest() {
        let mut settings = Settings::default();
        for n in 0..=MAX_HEADPHONES {
            settings.save_headphones(buds(&n.to_string()));
        }
        settings.save_headphones(Headphones {
            name: "Again".into(),
            ..buds("5")
        });
        assert_eq!(settings.headphones.len(), MAX_HEADPHONES);
        assert!(settings.headphones(Some("0")).is_none(), "the oldest went");
        assert_eq!(settings.headphones.last().unwrap().name, "Again");
        let json = br#"{"headphones": [{"device": "a", "name": "A", "gains": [0, 0, 0, 0, 0, 0, 0, 0, 0, 1], "on": true},
            {"device": "c", "name": "Old", "gains": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0], "on": true},
            {"device": "b", "name": "B", "gains": [1, 2], "on": true}, {"device": 4},
            {"device": "c", "name": "New", "gains": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0], "on": true}]}"#;
        let read = Settings::parse(json).headphones;
        let names: Vec<&str> = read.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(
            names,
            ["A", "New"],
            "only whole ones, the newest per device"
        );
        let long = |device: &str, name: &str| {
            let json = format!(
                r#"{{"headphones": [{{"device": "{device}", "name": "{name}", "gains": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0], "on": true}}]}}"#
            );
            Settings::parse(json.as_bytes()).headphones.len()
        };
        assert_eq!(long("d", &"n".repeat(crate::autoeq::MAX_NAME)), 1);
        assert_eq!(long("d", &"n".repeat(crate::autoeq::MAX_NAME + 1)), 0);
        assert_eq!(long(&"d".repeat(MAX_DEVICE_ID + 1), "n"), 0);
        let many: Vec<String> = (0..=MAX_HEADPHONES)
            .map(|n| serde_json::to_string(&buds(&n.to_string())).unwrap())
            .collect();
        let json = format!(r#"{{"headphones": [{}]}}"#, many.join(","));
        let read = Settings::parse(json.as_bytes()).headphones;
        assert_eq!(read.len(), MAX_HEADPHONES);
        assert_eq!(read[0].device, "1", "the oldest went");
    }

    #[test]
    fn fills_missing_fields_with_defaults() {
        let settings: Settings = serde_json::from_str(r#"{"volume":0.5}"#).unwrap();
        assert_eq!(settings.volume, 0.5);
        assert_eq!(settings.normalise, crate::audio::Normalise::Normal);
        assert!(!settings.crossfade, "off until chosen");
        assert!(!settings.automix, "off until chosen");
        assert!(!settings.albums_by_artist, "YouTube's order until chosen");
        assert!(!settings.block_ai, "off until chosen");
        assert!(
            CROSSFADE_SECS.contains(&settings.crossfade_secs),
            "a length Settings offers"
        );
        assert!(settings.pause_on_unplug);
        assert!(!settings.own_flacs, "off until chosen");
        assert_eq!(settings.quality, Quality::High);
        assert_eq!(settings.audio_cache_mb, DEFAULT_AUDIO_CACHE_MB);
    }

    #[test]
    fn reads_only_an_audio_cache_size_settings_offers() {
        let mb = |json: &str| Settings::parse(json.as_bytes()).audio_cache_mb;
        assert_eq!(mb(r#"{"audio_cache_mb":40}"#), 40);
        assert_eq!(mb(r#"{"audio_cache_mb":250}"#), 250);
        assert_eq!(mb(r#"{"audio_cache_mb":300}"#), DEFAULT_AUDIO_CACHE_MB);
        assert_eq!(mb(r#"{"audio_cache_mb":"big"}"#), DEFAULT_AUDIO_CACHE_MB);
        assert!(AUDIO_CACHE_MB.contains(&DEFAULT_AUDIO_CACHE_MB));
        assert_eq!(mb_bytes(Settings::default().audio_cache_mb), 500_000_000);
    }

    #[test]
    fn reads_only_a_radio_length_settings_offers() {
        let minutes = |json: &str| Settings::parse(json.as_bytes()).radio_max_minutes;
        assert_eq!(minutes("{}"), 0, "no limit until chosen");
        assert_eq!(minutes(r#"{"radio_max_minutes":8}"#), 8);
        assert_eq!(minutes(r#"{"radio_max_minutes":7}"#), 0);
        assert!(!Settings::parse(b"{}").radio_songs_only);
    }

    #[test]
    fn reads_only_a_play_delay_settings_offers() {
        let after = |json: &str| Settings::parse(json.as_bytes()).play_counts_after;
        assert_eq!(after("{}"), 30, "as before the setting");
        assert_eq!(after(r#"{"play_counts_after":60}"#), 60);
        assert_eq!(after(r#"{"play_counts_after":45}"#), 30);
        assert!(!Settings::parse(b"{}").history_paused);
        assert!(Settings::parse(br#"{"history_paused":true}"#).history_paused);
    }

    #[test]
    fn shows_the_length_until_time_left_is_chosen() {
        assert!(!Settings::parse(b"{}").show_time_left);
        let on = Settings::parse(br#"{"show_time_left":true}"#);
        assert!(on.show_time_left);
        assert!(Settings::parse(&serde_json::to_vec(&on).unwrap()).show_time_left);
    }

    #[test]
    fn reads_normalise_from_older_versions() {
        use crate::audio::Normalise;
        let level = |json: &str| Settings::parse(json.as_bytes()).normalise;
        assert_eq!(level(r#"{"normalise":false}"#), Normalise::Off);
        assert_eq!(level(r#"{"normalise":true}"#), Normalise::Normal);
        let quiet = Settings {
            normalise: Normalise::Quiet,
            ..Default::default()
        };
        let json = serde_json::to_string(&quiet).unwrap();
        assert_eq!(level(&json), Normalise::Quiet, "and its own");
    }

    #[test]
    fn reads_crossfeed_from_older_versions() {
        use crate::audio::Crossfeed;
        let level = |json: &str| Settings::parse(json.as_bytes()).crossfeed;
        assert_eq!(level(r#"{"crossfeed":false}"#), Crossfeed::Off);
        assert_eq!(level(r#"{"crossfeed":true}"#), Crossfeed::Medium);
        let strong = Settings {
            crossfeed: Crossfeed::Strong,
            ..Default::default()
        };
        let json = serde_json::to_string(&strong).unwrap();
        assert_eq!(level(&json), Crossfeed::Strong, "and its own");
        assert_eq!(Settings::parse(br#"{"reverb_mix":3}"#).reverb_mix, 1.0);
    }

    #[test]
    fn reads_quality_from_older_versions() {
        let quality = |json: &str| Settings::parse(json.as_bytes()).quality;
        assert_eq!(quality(r#"{"premium_audio":false}"#), Quality::Normal);
        assert_eq!(quality(r#"{"premium_audio":true}"#), Quality::High);
        assert_eq!(
            quality(r#"{"premium_audio":false,"quality":"high"}"#),
            Quality::High,
            "a later version's own choice"
        );
        assert_eq!(
            Quality::from_index(Quality::Normal.index()),
            Quality::Normal
        );
        assert_eq!(Quality::High.max_kbps(), None);
    }

    #[test]
    fn a_metered_quality_applies_only_while_metered() {
        let mut settings = Settings::parse(br#"{"quality":"normal"}"#);
        assert_eq!(settings.metered_quality, None, "the same until chosen");
        let now = settings.quality_now(|| panic!("asked though unset"));
        assert_eq!(now, Quality::Normal);
        settings.metered_quality = Some(Quality::Low);
        assert_eq!(settings.quality_now(|| true), Quality::Low);
        assert_eq!(settings.quality_now(|| false), Quality::Normal);
        let json = serde_json::to_string(&settings).unwrap();
        let back = Settings::parse(json.as_bytes()).metered_quality;
        assert_eq!(back, Some(Quality::Low));
    }

    #[test]
    fn looks_and_accents_round_trip_their_index() {
        for (i, accent) in Accent::ALL.into_iter().enumerate() {
            assert_eq!(accent.index(), i as i32, "ALL is in declaration order");
            assert_eq!(Accent::from_index(accent.index()), accent);
        }
        assert_eq!(Accent::from_index(-1), Accent::Lily);
        assert_eq!(Accent::from_index(99), Accent::Lily);
        assert_eq!(Accent::Artwork.rgb(), None);
        for look in [Look::Dark, Look::Light, Look::Black, Look::System] {
            assert_eq!(Look::from_index(look.index()), look);
        }
        let settings: Settings =
            serde_json::from_str(r#"{"look":"black","accent":"artwork"}"#).unwrap();
        assert_eq!(
            (settings.look, settings.accent),
            (Look::Black, Accent::Artwork)
        );
    }

    #[test]
    fn looks_load_as_before_and_system_round_trips() {
        let look = |json: &str| Settings::parse(json.as_bytes()).look;
        assert_eq!(look("{}"), Look::Black);
        assert_eq!(look(r#"{"look":"dark"}"#), Look::Dark);
        assert_eq!(look(r#"{"look":"light"}"#), Look::Light);
        let system = Settings {
            look: Look::System,
            ..Default::default()
        };
        let json = serde_json::to_string(&system).unwrap();
        assert!(json.contains(r#""look":"system""#));
        assert_eq!(look(&json), Look::System);
    }

    // Asserts Windows' own behaviour (collation, Win32 error codes, file
    // sharing, drive letters or the bundled Win32 sort keys); off Windows the
    // behaviour under it does not exist to assert.
    #[cfg(windows)]
    #[test]
    fn hotkeys_save_by_name_and_drop_bad_entries() {
        let mut settings = Settings::default();
        settings.hotkeys[Command::VolumeUp as usize] = Hotkey {
            key: 0x26,
            modifiers: 3,
            on: true,
        };
        let json = serde_json::to_string(&settings).unwrap();
        assert!(json.contains(r#""hotkeys":{"volume_up":{"key":38,"modifiers":3,"on":true}}"#));
        assert_eq!(Settings::parse(json.as_bytes()).hotkeys, settings.hotkeys);

        let parsed = Settings::parse(
            br#"{"hotkeys":{
                "next":{"key":80,"modifiers":2,"on":true},
                "previous":{"key":80,"modifiers":2,"on":true},
                "play_pause":{"key":80,"modifiers":0,"on":true},
                "show_hide":{"key":124,"modifiers":0,"on":false},
                "volume_down":"nonsense",
                "dance":{"key":81,"modifiers":2,"on":true}
            },"volume":0.5}"#,
        );
        let keys = parsed.hotkeys;
        assert_eq!(keys[Command::Next as usize].key, 80);
        assert!(!keys[Command::Previous as usize].is_set());
        assert!(!keys[Command::PlayPause as usize].is_set());
        assert_eq!(keys[Command::ShowHide as usize].key, 124);
        assert!(!keys[Command::VolumeDown as usize].is_set());
        assert_eq!(parsed.volume, 0.5);
    }

    fn round_trip(settings: &Settings) -> Settings {
        Settings::default().with_backup(
            Settings::from_backup(&settings.backup().unwrap())
                .unwrap()
                .settings,
        )
    }

    #[test]
    fn a_backup_carries_the_preferences() {
        let mut settings = Settings {
            look: Look::Light,
            speed: 1.25,
            balance: 0.5,
            radio_max_minutes: 8,
            radio_songs_only: true,
            youtube_history: false,
            blocked_artists: [crate::api::ArtistRef {
                id: Some("UC1".into()),
                name: "Currents".into(),
            }]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        settings.equaliser_gains[0] = 6.0;
        let preferences = settings.clone();
        settings.volume = 0.3;
        settings.muted = true;
        settings.repeat = 2;
        assert_eq!(
            round_trip(&settings),
            preferences,
            "the player's state stays"
        );
    }

    #[test]
    fn a_backup_leaves_this_pcs_own_out() {
        let here = Settings {
            account_photo: Some("https://photo.example/me".into()),
            local_folders: vec![PathBuf::from(r"C:\Music\Mine")],
            output_device: Some(OutputDevice {
                id: "device-id".into(),
                name: "Speakers".into(),
            }),
            headphones: vec![buds("buds-id")],
            premium_account: true,
            volume: 0.3,
            ..Default::default()
        };
        let json = String::from_utf8(here.backup().unwrap()).unwrap();
        for own in ["photo.example", "Mine", "device-id", "buds-id"] {
            assert!(!json.contains(own), "{own} is left out");
        }
        assert_eq!(round_trip(&here), Settings::default());

        let mut held = here.clone();
        held.blocked_artists.hold_ai(Some(&Blocked::default()));
        held.blocked_artists
            .set_ai_list(["Listed"].into_iter().collect());
        let restored = held.restoring(Settings {
            look: Look::Dark,
            volume: 1.0,
            ..Default::default()
        });
        assert_eq!(restored.look, Look::Dark);
        assert_eq!(restored.volume, 0.3);
        assert_eq!(restored.local_folders, here.local_folders);
        assert_eq!(restored.headphones, here.headphones);
        assert_eq!(restored.account_photo, here.account_photo);
        assert!(restored.premium_account);
        assert!(
            restored.blocked_artists.ai_list().is_some(),
            "the run's AI list stays"
        );
    }

    #[test]
    fn restores_only_a_lily_backup() {
        let whole = Settings::default().backup().unwrap();
        assert!(Settings::from_backup(&whole[..whole.len() / 2]).is_err());
        for json in [
            r#"{"look": "dark"}"#,
            r#"{"app": "Other", "version": 1, "settings": {}}"#,
            r#"{"app": "Lily", "version": 1}"#,
            r#"{"app": "Lily", "version": 1, "settings": [1]}"#,
            r#"{"app": "Lily", "version": 2, "settings": {}}"#,
            r#"{"app": "Lily", "version": 0, "settings": {}}"#,
            "[]",
        ] {
            assert!(Settings::from_backup(json.as_bytes()).is_err(), "{json}");
        }
        let lone = br#"{"app": "Lily", "version": 1, "settings": {"speed": 99, "accent": 3, "equaliser_gains": [99, 0, 0, 0, 0, 0, 0, 0, 0, 0]}}"#;
        let here = Settings {
            radio_songs_only: true,
            accent: Accent::Blue,
            ..Default::default()
        };
        let settings = here.with_backup(Settings::from_backup(lone).unwrap().settings);
        assert!(settings.radio_songs_only, "one the backup lacks stays");
        assert_eq!(
            settings.speed,
            crate::audio::MAX_SPEED,
            "clamped as on load"
        );
        assert_eq!(settings.equaliser_gains[0], crate::audio::eq::MAX_DB);
        assert_eq!(
            settings.accent,
            Accent::Blue,
            "a value that won't read stays as it was"
        );
    }

    #[test]
    fn system_shows_light_or_black_and_others_never_ask() {
        assert_eq!(Look::System.resolve(|| true), Look::Light);
        assert_eq!(Look::System.resolve(|| false), Look::Black);
        for look in [Look::Dark, Look::Light, Look::Black] {
            assert_eq!(look.resolve(|| unreachable!()), look);
        }
    }

    #[test]
    fn rejects_backups_with_zero_recognised_keys() {
        for json in [
            r#"{"app": "Lily", "version": 1, "settings": {}}"#,
            r#"{"app": "Lily", "version": 1, "settings": {"unknown_key": 1, "other": true}}"#,
        ] {
            assert_eq!(
                Settings::from_backup(json.as_bytes()).err(),
                Some(tr!(
                    "This backup has no settings this version of Lily can use."
                )),
                "{json}"
            );
        }
        assert_eq!(
            Settings::from_backup(br#"{"app": "Lily", "version": 2, "settings": {}}"#).err(),
            Some(tr!("This backup is from a newer version of Lily.")),
        );
        assert!(
            Settings::from_backup(
                br#"{"app": "Lily", "version": 1, "settings": {"look": "dark"}}"#
            )
            .is_ok()
        );
        assert!(
            Settings::from_backup(
                br#"{"app": "Lily", "version": 1, "settings": {"premium_audio": false}}"#
            )
            .is_ok()
        );
    }

    #[test]
    fn list_sorts_keep_the_latest_and_forget_the_default() {
        use crate::api::LibrarySort;
        let read = Settings::parse(
            br#"{"list_sorts": [{"id": "PLa", "by": "title", "reversed": true},
                {"id": "PLb", "by": "year"}, {"id": "PLa", "by": "artist"}, {"id": 5}]}"#,
        );
        assert_eq!(read.list_sort("PLa"), (LibrarySort::Title, true));
        assert_eq!(
            read.list_sort("PLb"),
            (LibrarySort::Added, false),
            "not a list order"
        );
        assert_eq!(read.list_sorts.len(), 1, "repeats and bad entries dropped");

        let mut settings = Settings::default();
        for n in 0..=KEPT_LIST_SORTS {
            settings.set_list_sort(&format!("PL{n}"), LibrarySort::Duration, false);
        }
        assert_eq!(settings.list_sorts.len(), KEPT_LIST_SORTS);
        assert_eq!(settings.list_sorts[0].id, format!("PL{KEPT_LIST_SORTS}"));
        assert_eq!(
            settings.list_sort("PL0"),
            (LibrarySort::Added, false),
            "oldest gone"
        );
        settings.set_list_sort("PL5", LibrarySort::Added, false);
        assert!(settings.list_sorts.iter().all(|s| s.id != "PL5"));
        assert_eq!(settings.list_sorts.len(), KEPT_LIST_SORTS - 1);
    }

    #[test]
    fn migrates_albums_by_artist_to_library_sorts_once() {
        use crate::api::{LibraryList, LibrarySort};
        let old = Settings::parse(br#"{"albums_by_artist": true}"#);
        assert_eq!(old.library_sort(LibraryList::Albums), LibrarySort::Artist);

        let explicit = Settings::parse(br#"{"albums_by_artist": true, "library_sorts": {}}"#);
        assert_eq!(
            explicit.library_sort(LibraryList::Albums),
            LibrarySort::Added,
            "explicit library_sorts suppresses migration"
        );

        let partial = Settings::parse(
            br#"{"library_sorts": {"albums": "year", "playlists": "year", "bogus": "title"}}"#,
        );
        assert_eq!(partial.library_sort(LibraryList::Albums), LibrarySort::Year);
        assert_eq!(
            partial.library_sort(LibraryList::Playlists),
            LibrarySort::Added,
            "unsupported sort for a list drops only itself"
        );

        let old_backup = Settings::from_backup(
            br#"{"app": "Lily", "version": 1, "settings": {"albums_by_artist": true}}"#,
        )
        .unwrap()
        .settings;
        let restored = Settings::default().with_backup(old_backup);
        assert_eq!(
            restored.library_sort(LibraryList::Albums),
            LibrarySort::Artist
        );
    }

    #[test]
    fn clamps_the_lyrics_offset() {
        let offset = |json: &[u8]| Settings::parse(json).lyrics_offset;
        assert_eq!(offset(b"{}"), 0);
        assert_eq!(offset(br#"{"lyrics_offset": -13}"#), -13);
        assert_eq!(offset(br#"{"lyrics_offset": 90}"#), MAX_LYRICS_OFFSET);
        assert_eq!(offset(br#"{"lyrics_offset": -90}"#), -MAX_LYRICS_OFFSET);
    }

    #[test]
    fn reads_lyrics_translation_from_booleans_and_modes() {
        assert_eq!(
            Settings::parse(b"{}").lyrics_translation,
            LyricsTranslation::Off
        );
        assert_eq!(
            Settings::parse(br#"{"lyrics_translation": true}"#).lyrics_translation,
            LyricsTranslation::Under
        );
        assert_eq!(
            Settings::parse(br#"{"lyrics_translation": false}"#).lyrics_translation,
            LyricsTranslation::Off
        );
        assert_eq!(
            Settings::parse(br#"{"lyrics_translation": "under"}"#).lyrics_translation,
            LyricsTranslation::Under
        );
        let only = Settings::parse(br#"{"lyrics_translation": "only"}"#);
        assert_eq!(only.lyrics_translation, LyricsTranslation::Only);
        assert!(only.lyrics_translations && only.translates_lyrics());
        let migrated = Settings::parse(br#"{"lyrics_translations": true}"#);
        assert_eq!(
            migrated.lyrics_translation,
            LyricsTranslation::Under,
            "legacy bool migrates when lyrics_translation is absent"
        );
        assert!(migrated.lyrics_translations && migrated.translates_lyrics());
        let explicit_off =
            Settings::parse(br#"{"lyrics_translations": true, "lyrics_translation": "off"}"#);
        assert_eq!(
            explicit_off.lyrics_translation,
            LyricsTranslation::Off,
            "explicit mode wins over legacy bool"
        );
        assert!(!explicit_off.lyrics_translations && !explicit_off.translates_lyrics());
        assert_eq!(LyricsTranslation::Off.next(), LyricsTranslation::Under);
        assert_eq!(LyricsTranslation::Under.next(), LyricsTranslation::Only);
        assert_eq!(LyricsTranslation::Only.next(), LyricsTranslation::Off);
    }

    #[test]
    fn validates_content_locale_and_sponsorblock_and_folders() {
        use crate::api::{Card, CardKind};
        use crate::sponsorblock::SegmentCategory;

        // Content locale validation.
        let ok = Settings::parse(br#"{"content_language": "ja", "content_region": "JP"}"#);
        assert_eq!(ok.content_language.as_deref(), Some("ja"));
        assert_eq!(ok.content_region.as_deref(), Some("JP"));

        let bad_backup = Settings::from_backup(
            br#"{"app": "Lily", "version": 1, "settings": {"content_language": "zz", "content_region": "AD"}}"#,
        )
        .unwrap()
        .settings;
        let kept = ok.with_backup(bad_backup);
        assert_eq!(kept.content_language.as_deref(), Some("ja"));
        assert_eq!(kept.content_region.as_deref(), Some("JP"));

        // SponsorBlock defaults, empty override, and resilient unknown drop.
        assert_eq!(
            Settings::parse(b"{}").sponsor_block,
            HashSet::from([SegmentCategory::MusicOfftopic])
        );
        assert!(
            Settings::parse(br#"{"sponsor_block": []}"#)
                .sponsor_block
                .is_empty()
        );
        assert_eq!(
            Settings::parse(br#"{"sponsor_block": ["sponsor", "future_cat"]}"#).sponsor_block,
            HashSet::from([SegmentCategory::Sponsor])
        );

        // Playlist folders CRUD and resilient parse.
        let mut settings = Settings::default();
        let mix = Card::bare(CardKind::Playlist, "PL1", "Mix");
        assert!(settings.create_folder("  ", None).is_none());
        let chill = settings
            .create_folder(" Chill ", Some(mix.clone()))
            .unwrap();
        let gym = settings.create_folder("Gym", None).unwrap();
        assert_ne!(chill.id, gym.id);
        assert_eq!(
            settings
                .folder_of(CardKind::Playlist, "PL1")
                .map(|f| f.id.as_str()),
            Some(chill.id.as_str())
        );
        assert!(settings.add_to_folder(&gym.id, mix.clone()));
        assert_eq!(
            settings
                .folder_of(CardKind::Playlist, "PL1")
                .map(|f| f.id.as_str()),
            Some(gym.id.as_str()),
            "moved out of Chill into Gym"
        );
        assert!(settings.folders[0].playlists.is_empty());
        assert!(settings.rename_folder(&gym.id, "Workout"));
        assert_eq!(settings.folders[1].name, "Workout");
        settings.retitle_in_folders("PL1", "Renamed Mix");
        assert_eq!(settings.folders[1].playlists[0].title, "Renamed Mix");
        assert!(settings.remove_from_folder(CardKind::Playlist, "PL1"));
        assert!(settings.folder_of(CardKind::Playlist, "PL1").is_none());
        assert!(settings.delete_folder(&chill.id));
        assert_eq!(settings.folders.len(), 1);

        let corrupt = br#"{"folders": [
            {"id": "f1", "name": "Good", "playlists": [{"kind": "Playlist", "id": "PL1", "title": "Mix"}, {"kind": "Bogus"}]},
            {"id": "", "name": "Bad"},
            {"id": "f2", "name": "  "}
        ]}"#;
        let parsed = Settings::parse(corrupt);
        assert_eq!(parsed.folders.len(), 1);
        assert_eq!(parsed.folders[0].playlists.len(), 1);
        assert_eq!(parsed.folders[0].playlists[0].id, "PL1");

        // New preferences round-trip cleanly through backup.
        let mut prefs = Settings {
            content_language: Some("fr".into()),
            content_region: Some("FR".into()),
            library_layout: LibraryLayout::Compact,
            new_releases: NewReleases::YourArtists,
            hides_podcasts: true,
            oldest_first_shows: HashSet::from(["PLshow".into()]),
            hides_listened: true,
            explicit_filter: ExplicitFilter::Skip,
            lyrics_translations: true,
            lyrics_translation: LyricsTranslation::Only,
            lyrics_offset: -7,
            skip_silence: true,
            sponsor_block: HashSet::from([SegmentCategory::Sponsor, SegmentCategory::Intro]),
            ..Default::default()
        };
        prefs.blocked_songs.block(&crate::api::Track {
            id: "v1".into(),
            title: "Skip Me".into(),
            ..Default::default()
        });
        prefs.create_folder("Saved", Some(mix));
        assert_eq!(round_trip(&prefs), prefs);
    }

    #[test]
    fn discord_settings_default_parse_and_round_trip_through_backup() {
        let defaults = Settings::parse(b"{}");
        assert_eq!(defaults.discord_display, DiscordDisplay::Song);
        assert!(defaults.discord_show_paused);
        assert!(defaults.discord_show_button);
        assert!(!defaults.discord_hide_episodes);

        for (i, mode) in [
            DiscordDisplay::Song,
            DiscordDisplay::Artist,
            DiscordDisplay::App,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(mode.index(), i as i32);
            assert_eq!(DiscordDisplay::from_index(mode.index()), mode);
        }
        assert_eq!(DiscordDisplay::from_index(-1), DiscordDisplay::Song);
        assert_eq!(DiscordDisplay::from_index(9), DiscordDisplay::Song);

        let corrupt = Settings::parse(
            br#"{"discord_display": "bogus", "discord_show_paused": false, "discord_show_button": false, "discord_hide_episodes": true}"#,
        );
        assert_eq!(corrupt.discord_display, DiscordDisplay::Song);
        assert!(!corrupt.discord_show_paused);
        assert!(!corrupt.discord_show_button);
        assert!(corrupt.discord_hide_episodes);

        let custom = Settings {
            discord_display: DiscordDisplay::Artist,
            discord_show_paused: false,
            discord_show_button: false,
            discord_hide_episodes: true,
            ..Default::default()
        };
        assert_eq!(round_trip(&custom), custom);
    }

    #[test]
    fn fill_censored_lyrics_defaults_true_and_restores_from_backup() {
        assert!(Settings::default().fill_censored_lyrics);
        assert!(Settings::parse(b"{}").fill_censored_lyrics);
        assert!(
            serde_json::from_str::<Settings>(r#"{"volume": 0.5}"#)
                .unwrap()
                .fill_censored_lyrics
        );
        assert!(!Settings::parse(br#"{"fill_censored_lyrics": false}"#).fill_censored_lyrics);

        let bad = Settings::parse(br#"{"fill_censored_lyrics": "nope", "volume": 0.4}"#);
        assert!(bad.fill_censored_lyrics);
        assert_eq!(bad.volume, 0.4);

        let mut local = Settings::default();
        let backup_off = Settings {
            fill_censored_lyrics: false,
            ..Default::default()
        };
        assert!(!local.restoring(backup_off.clone()).fill_censored_lyrics);
        assert_eq!(round_trip(&backup_off), backup_off);

        local.fill_censored_lyrics = false;
        assert!(local.restoring(Settings::default()).fill_censored_lyrics);

        let partial = Settings::from_backup(
            br#"{"app": "Lily", "version": 1, "settings": {"fill_censored_lyrics": false}}"#,
        )
        .unwrap()
        .settings;
        assert!(
            !Settings::default()
                .with_backup(partial)
                .fill_censored_lyrics
        );
    }

    #[test]
    fn scrobble_percent_and_new_options_validate_and_fallback_cleanly() {
        assert_eq!(Settings::default().scrobble_percent, 50);
        assert_eq!(Settings::parse(b"{}").scrobble_percent, 50);
        for pct in SCROBBLE_PERCENTS {
            let json = format!(r#"{{"scrobble_percent": {pct}}}"#);
            assert_eq!(Settings::parse(json.as_bytes()).scrobble_percent, pct);
        }
        for unsupported in [25, 60] {
            let json = format!(r#"{{"scrobble_percent": {unsupported}, "volume": 0.4}}"#);
            let invalid_pct = Settings::parse(json.as_bytes());
            assert_eq!(invalid_pct.scrobble_percent, 50);
            assert_eq!(invalid_pct.volume, 0.4);
        }

        let keep_base = Settings {
            scrobble_percent: 75,
            start_page: StartPage::Library,
            keep_screen_on: KeepScreenOn::Lyrics,
            ..Default::default()
        };
        let bad_backup = Settings::from_backup(
            br#"{"app": "Lily", "version": 1, "settings": {"scrobble_percent": 60, "start_page": "search", "keep_screen_on": "always"}}"#,
        )
        .unwrap()
        .settings;
        let kept = keep_base.with_backup(bad_backup);
        assert_eq!(kept.scrobble_percent, 75);
        assert_eq!(kept.start_page, StartPage::Library);
        assert_eq!(kept.keep_screen_on, KeepScreenOn::Lyrics);

        let unknown_enums = Settings::parse(
            br#"{"start_page": "search", "keep_screen_on": "always", "volume": 0.3}"#,
        );
        assert_eq!(unknown_enums.start_page, StartPage::Home);
        assert_eq!(unknown_enums.keep_screen_on, KeepScreenOn::Never);
        assert_eq!(unknown_enums.volume, 0.3);

        for (i, page) in StartPage::ALL.into_iter().enumerate() {
            assert_eq!(page.index(), i as i32);
            assert_eq!(StartPage::from_index(page.index()), page);
        }
        assert_eq!(StartPage::from_index(-1), StartPage::Home);
        assert_eq!(StartPage::from_index(99), StartPage::Home);
        assert_eq!(StartPage::LocalFiles.route(), crate::api::Route::LocalFiles);
        assert_eq!(
            Settings::parse(br#"{"start_page": "local"}"#).start_page,
            StartPage::LocalFiles
        );

        for (i, mode) in [
            KeepScreenOn::Never,
            KeepScreenOn::Player,
            KeepScreenOn::Lyrics,
            KeepScreenOn::Both,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(mode.index(), i as i32);
            assert_eq!(KeepScreenOn::from_index(mode.index()), mode);
        }
        assert_eq!(KeepScreenOn::from_index(-1), KeepScreenOn::Never);
        assert_eq!(KeepScreenOn::from_index(99), KeepScreenOn::Never);
    }

    #[test]
    fn camel_case_backup_keys_restore_and_never_cost_a_file_its_settings() {
        // a file holding both spellings keeps every setting rather than failing whole
        let both = Settings::parse(
            br#"{"startTab": "library", "start_page": "history", "scrobblePercent": 25, "volume": 0.3}"#,
        );
        assert_eq!(both.start_page, StartPage::History);
        assert_eq!(both.scrobble_percent, DEFAULT_SCROBBLE_PERCENT);
        assert_eq!(both.volume, 0.3);

        let both_in_backup = Settings::from_backup(
            br#"{"app": "Lily", "version": 1, "settings": {"startTab": "library", "start_page": "history"}}"#,
        )
        .unwrap()
        .settings;
        assert_eq!(
            Settings::default().with_backup(both_in_backup).start_page,
            StartPage::History
        );

        let backup_json = br#"{"app": "Lily", "version": 1, "settings": {
            "scrobblePercent": 90,
            "lastFMLove": true,
            "avoidQueueDuplicates": true,
            "tapKeepsQueue": true,
            "startTab": "library",
            "keepScreenOn": "both"
        }}"#;
        let restored =
            Settings::default().with_backup(Settings::from_backup(backup_json).unwrap().settings);
        assert_eq!(restored.scrobble_percent, 90);
        assert!(restored.lastfm_love);
        assert!(restored.avoid_queue_duplicates);
        assert!(restored.tap_keeps_queue);
        assert_eq!(restored.start_page, StartPage::Library);
        assert_eq!(restored.keep_screen_on, KeepScreenOn::Both);

        let bad_alias = br#"{"app": "Lily", "version": 1, "settings": {"scrobblePercent": 60}}"#;
        let base = Settings {
            scrobble_percent: 75,
            ..Default::default()
        };
        let kept = base.with_backup(Settings::from_backup(bad_alias).unwrap().settings);
        assert_eq!(kept.scrobble_percent, 75);
    }

    #[test]
    fn effective_locale_resolves_overrides_and_falls_back_to_app_language() {
        let custom = Settings {
            content_language: Some("ja".into()),
            content_region: Some("JP".into()),
            ..Default::default()
        };
        assert_eq!(custom.effective_locale(), ("ja".into(), Some("JP".into())));

        let defaults = Settings::default();
        assert_eq!(
            defaults.effective_locale(),
            (crate::i18n::youtube_language().into(), None)
        );

        let invalid = Settings {
            content_language: Some("zz".into()),
            content_region: Some("Q1".into()),
            ..Default::default()
        };
        assert_eq!(invalid.effective_locale(), defaults.effective_locale());
    }

    #[test]
    fn drop_caches_if_locale_changed_removes_caches_before_updating_stamp() {
        let dir = std::env::temp_dir().join(format!("lily-locale-stamp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let stamp_path = dir.join(PAGES_LOCALE_FILE);

        // first launch writes the stamp without dropping caches
        let mut drops = 0;
        drop_caches_if_locale_changed_in(&dir, "en", Some("US"), || drops += 1);
        assert_eq!(drops, 0);
        assert_eq!(std::fs::read_to_string(&stamp_path).unwrap(), "en|US\n");

        // matching locale does nothing
        drop_caches_if_locale_changed_in(&dir, "en", Some("US"), || drops += 1);
        assert_eq!(drops, 0);

        // if cache removal aborts mid-way, the old stamp stays on disk so the next launch retries
        let aborted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            drop_caches_if_locale_changed_in(&dir, "ja", Some("JP"), || {
                panic!("simulated crash before stamp update");
            });
        }));
        assert!(aborted.is_err());
        assert_eq!(std::fs::read_to_string(&stamp_path).unwrap(), "en|US\n");

        // changed locale drops caches while the old stamp is still on disk, then writes the new one
        let pages_dir = dir.join("pages");
        let home_file = dir.join("home.json");
        let artists_file = dir.join("library-artists.json");
        std::fs::create_dir_all(&pages_dir).unwrap();
        std::fs::write(pages_dir.join("cached.json"), b"{}").unwrap();
        std::fs::write(&home_file, b"{}").unwrap();
        std::fs::write(&artists_file, b"{}").unwrap();

        drop_caches_if_locale_changed_in(&dir, "ja", None, || {
            assert_eq!(std::fs::read_to_string(&stamp_path).unwrap(), "en|US\n");
            let _ = std::fs::remove_dir_all(&pages_dir);
            let _ = std::fs::remove_file(&home_file);
            let _ = std::fs::remove_file(&artists_file);
            drops += 1;
        });
        assert_eq!(drops, 1);
        assert!(!pages_dir.exists() && !home_file.exists() && !artists_file.exists());
        assert_eq!(std::fs::read_to_string(&stamp_path).unwrap(), "ja|\n");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn drop_caches_for_locale_drops_once_before_writing_stamp() {
        let dir = std::env::temp_dir().join(format!("lily-locale-drop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let stamp_path = dir.join(PAGES_LOCALE_FILE);
        let saves = Saves::new();

        // drops once and writes the stamp even when no stamp existed yet
        let mut drops = 0;
        drop_caches_for_locale_in(&saves, saves.ticket(), &dir, "ja", Some("JP"), || {
            assert!(!stamp_path.exists());
            drops += 1;
        });
        assert_eq!(drops, 1);
        assert_eq!(std::fs::read_to_string(&stamp_path).unwrap(), "ja|JP\n");

        // still drops once even when the target locale already matches the stamp
        drop_caches_for_locale_in(&saves, saves.ticket(), &dir, "ja", Some("JP"), || {
            assert_eq!(std::fs::read_to_string(&stamp_path).unwrap(), "ja|JP\n");
            drops += 1;
        });
        assert_eq!(drops, 2);

        // preserves the previous stamp if cache dropping aborts mid-way
        let aborted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            drop_caches_for_locale_in(&saves, saves.ticket(), &dir, "fr", None, || {
                panic!("simulated crash before stamp update");
            });
        }));
        assert!(aborted.is_err());
        assert_eq!(std::fs::read_to_string(&stamp_path).unwrap(), "ja|JP\n");

        // an older locale ticket arriving after a newer one skips dropping and keeps the newer stamp
        let older = saves.ticket();
        let newer = saves.ticket();
        drop_caches_for_locale_in(&saves, newer, &dir, "en", Some("US"), || {
            drops += 1;
        });
        assert_eq!(drops, 3);
        assert_eq!(std::fs::read_to_string(&stamp_path).unwrap(), "en|US\n");

        drop_caches_for_locale_in(&saves, older, &dir, "de", Some("DE"), || {
            drops += 1;
        });
        assert_eq!(drops, 3);
        assert_eq!(std::fs::read_to_string(&stamp_path).unwrap(), "en|US\n");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hidden_listen_again_round_trips_clears_on_empty_backup_and_is_recognised() {
        use crate::api::{Card, CardKind};

        // a backup containing only hidden_from_listen_again is accepted by recognises_any
        let only_hidden = Settings::from_backup(
            br#"{"app": "Lily", "version": 1, "settings": {"hidden_from_listen_again": [{"kind": "Song", "id": "s1", "title": "Track"}]}}"#,
        )
        .unwrap();
        assert!(Settings::recognises_any(&only_hidden.settings));
        let restored = Settings::default().with_backup(only_hidden.settings);
        assert!(
            restored
                .hidden_from_listen_again
                .contains(CardKind::Song, "s1")
        );

        // an empty backup serialises hidden_from_listen_again so restoring clears existing cards
        let empty_backup = Settings::default().backup().unwrap();
        let parsed_empty = Settings::from_backup(&empty_backup).unwrap();
        assert!(
            parsed_empty
                .settings
                .contains_key("hidden_from_listen_again")
        );

        let mut existing = Settings::default();
        existing
            .hidden_from_listen_again
            .hide(&Card::bare(CardKind::Album, "alb1", "Old Album"));
        assert!(!existing.hidden_from_listen_again.cards().is_empty());

        let cleared = existing.with_backup(parsed_empty.settings);
        assert!(cleared.hidden_from_listen_again.cards().is_empty());
        assert!(cleared.hidden_from_listen_again.ids().is_empty());

        // a backup holding only an empty hidden_from_listen_again array is recognised and clears
        let explicit_empty = Settings::from_backup(
            br#"{"app": "Lily", "version": 1, "settings": {"hidden_from_listen_again": []}}"#,
        )
        .unwrap();
        assert!(Settings::recognises_any(&explicit_empty.settings));
        let cleared_explicit = existing.with_backup(explicit_empty.settings);
        assert!(cleared_explicit.hidden_from_listen_again.cards().is_empty());
    }

    #[test]
    fn save_restored_lifts_hold_only_on_success_and_honors_tickets() {
        let dir =
            std::env::temp_dir().join(format!("lily-settings-restore-hold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("settings.json");
        std::fs::create_dir_all(&file).unwrap();
        std::fs::write(file.join("block"), b"1").unwrap();

        let hold = SaveHold::new();
        hold.set(true);
        let saves = Saves::new();
        let restored = Settings {
            look: Look::Light,
            ..Default::default()
        };

        // failed restore write keeps KEEP_SETTINGS_FILE held
        assert!(!restored.save_restored_in(&hold, &saves, saves.ticket(), &dir));
        assert!(hold.is_held());

        std::fs::remove_dir_all(&file).unwrap();
        let stale = saves.ticket();
        assert!(restored.save_restored_in(&hold, &saves, saves.ticket(), &dir));
        assert!(!hold.is_held());
        assert_eq!(
            Settings::parse(&std::fs::read(&file).unwrap()).look,
            Look::Light
        );

        // an older ticket arriving after restore must not overwrite the restored settings
        let older = Settings {
            look: Look::Dark,
            ..Default::default()
        };
        assert!(older.save_restored_in(&hold, &saves, stale, &dir));
        assert_eq!(
            Settings::parse(&std::fs::read(&file).unwrap()).look,
            Look::Light
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn library_reversed_and_list_sort_clamped_decode_resiliently() {
        use crate::api::{LibraryList, LibrarySort};

        assert!(Settings::default().library_reversed.is_empty());
        assert!(!Settings::default().library_reversed(LibraryList::Songs));
        assert!(Settings::parse(b"{}").library_reversed.is_empty());

        let resilient = Settings::parse(
            br#"{"library_reversed": ["songs", "radio", 42, "playlists"], "volume": 0.4}"#,
        );
        assert!(resilient.library_reversed(LibraryList::Songs));
        assert!(resilient.library_reversed(LibraryList::Playlists));
        assert!(!resilient.library_reversed(LibraryList::Albums));
        assert_eq!(resilient.volume, 0.4);
        assert!(
            Settings::parse(br#"{"library_reversed": "songs"}"#)
                .library_reversed
                .is_empty()
        );

        let mut base = Settings::default();
        base.library_reversed
            .extend([LibraryList::Songs, LibraryList::Albums]);
        assert_eq!(round_trip(&base), base);

        // Omitting library_reversed in a backup keeps existing choices; [] clears them.
        let omitted = Settings::from_backup(
            br#"{"app": "Lily", "version": 1, "settings": {"look": "dark"}}"#,
        )
        .unwrap()
        .settings;
        assert_eq!(
            base.with_backup(omitted).library_reversed,
            base.library_reversed
        );

        let cleared = Settings::from_backup(
            br#"{"app": "Lily", "version": 1, "settings": {"library_reversed": []}}"#,
        )
        .unwrap()
        .settings;
        assert!(base.with_backup(cleared).library_reversed.is_empty());

        let alias = Settings::from_backup(
            br#"{"app": "Lily", "version": 1, "settings": {"libraryReversed": ["artists"]}}"#,
        )
        .unwrap()
        .settings;
        assert_eq!(
            base.with_backup(alias).library_reversed,
            HashSet::from([LibraryList::Artists])
        );

        let card_allowed = [LibrarySort::Added, LibrarySort::Title];
        assert_eq!(
            clamp_list_sort((LibrarySort::Artist, false), &card_allowed),
            None
        );
        assert_eq!(
            clamp_list_sort((LibrarySort::Artist, true), &card_allowed),
            Some((LibrarySort::Added, true))
        );
        assert_eq!(
            clamp_list_sort((LibrarySort::Title, false), &card_allowed),
            Some((LibrarySort::Title, false))
        );
    }

    #[test]
    fn shows_home_chips_defaults_true_and_accepts_camel_case_alias() {
        assert!(Settings::default().shows_home_chips);
        assert!(Settings::parse(b"{}").shows_home_chips);
        assert!(!Settings::parse(br#"{"shows_home_chips": false}"#).shows_home_chips);
        assert!(Settings::parse(br#"{"shows_home_chips": "nope"}"#).shows_home_chips);

        let hidden = Settings {
            shows_home_chips: false,
            ..Default::default()
        };
        assert_eq!(round_trip(&hidden), hidden);

        let alias = Settings::from_backup(
            br#"{"app": "Lily", "version": 1, "settings": {"showsHomeChips": false}}"#,
        )
        .unwrap()
        .settings;
        assert!(!Settings::default().with_backup(alias).shows_home_chips);
    }

    #[test]
    fn equaliser_gains_clamps_extreme_and_non_finite_floats_before_interpolating() {
        let max_db = crate::audio::eq::MAX_DB;
        let six_extreme = Settings::parse(br#"{"equaliser_gains": [-3e38, 3e38, 0, 0, 0, 0]}"#);
        assert_eq!(six_extreme.equaliser_gains[0], -max_db);
        assert!(
            six_extreme
                .equaliser_gains
                .iter()
                .all(|db| db.is_finite() && db.abs() <= max_db)
        );

        // 1e39 overflows f32 to infinity on decode and must sanitise to 0 dB.
        let six_inf = Settings::parse(br#"{"equaliser_gains": [1e39, -1e39, 6, 0, 0, 0]}"#);
        assert_eq!(six_inf.equaliser_gains[0], 0.0);
        assert!(
            six_inf
                .equaliser_gains
                .iter()
                .all(|db| db.is_finite() && db.abs() <= max_db)
        );

        let ten_inf = Settings::parse(
            br#"{"equaliser_gains": [1e39, -3e38, 3e38, 0, 0, 0, 0, 0, 0, -1e39]}"#,
        );
        assert_eq!(ten_inf.equaliser_gains[0], 0.0);
        assert_eq!(ten_inf.equaliser_gains[1], -max_db);
        assert_eq!(ten_inf.equaliser_gains[2], max_db);
        assert_eq!(ten_inf.equaliser_gains[9], 0.0);
    }
}
