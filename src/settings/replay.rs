//! Replay: what played most each month from this PC's plays and imported history.
//! Only unsaved plays stay in memory; the file loads on open and merges on save.

mod story;

pub use story::{
    BingeTrackScope, Daypart, EraKind, EraPhase, ListeningEra, OpeningPrecision, PersonaEvidence,
    PersonaKind, ReplayStorySlide, ReplayYearStory,
};

use std::{
    cmp::{Ordering, Reverse},
    collections::{HashMap, HashSet},
    io,
    ops::Range,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use serde::{Deserialize, Serialize};

use super::{
    data_dir,
    files::{ReadJsonError, read_or_set_aside, try_read_json_within, try_write_json},
};
use crate::api::{
    self, Card, CardKind, ReplayDays, ReplayMonth, ReplayPeriod, Track,
    import::MAX_ROWS,
    listening_history::{HistoryPlay, HistorySource, ListeningHistory, SongKey},
};

const MONTHS_KEPT: usize = 36;
const SONGS_PER_MONTH: usize = 300;
/// Calendar days kept with per-song detail, counted back from the latest play.
const DAYS_KEPT: usize = 100;
/// A day of radio can run past this; its least played go, its total stays.
const SONGS_PER_DAY: usize = 100;
/// Upper bound for cached artist portraits so `replay.json` stays small.
const ARTIST_THUMBNAIL_LIMIT: usize = 500;
/// Earlier months offered beside this one, its year and all time.
const MONTHS_OFFERED: usize = 11;
/// Far past what the limits above let it grow to.
pub(super) const MOST_BYTES: u64 = 32 << 20;
/// Compact `replay.wal` into `replay.json` once the WAL exceeds 64 KiB.
const WAL_COMPACT_BYTES: u64 = 64 * 1024;
/// Silence that starts a new import span, so another file picked later can fill the gap.
const SPAN_GAP: i64 = 86_400;
/// Other apps time the same play slightly apart.
const SPAN_SLACK: i64 = 300;

/// Fewer days than this say little against the days before.
const CHANGE_MIN_DAYS: i64 = 7;
/// Less than half an hour before makes any change look huge.
const CHANGE_MIN_MS: u64 = 30 * 60_000;

const PLAY_STEPS: [u32; 9] = [10, 25, 50, 100, 250, 500, 1000, 2500, 5000];
const HOUR_STEPS: [u64; 9] = [10, 24, 50, 100, 250, 500, 1000, 2500, 5000];

/// Saves and reads go one at a time; holds the file as `load` or `artist_stats` last
/// read it, so repeated queries skip disk reads while both `replay.json` and `replay.wal` match.
static FILE: Mutex<Option<(PathBuf, FileStamp, Replay)>> = Mutex::new(None);

/// When a file was last written and its size.
type Stamp = (std::time::SystemTime, u64);

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    json: Option<Stamp>,
    wal: Option<Stamp>,
}

fn wal_path(path: &Path) -> PathBuf {
    path.with_extension("wal")
}

/// Where `write` puts the new file until the WAL it folds in is gone.
fn staged_path(path: &Path) -> PathBuf {
    path.with_extension("compacted")
}

/// Ends a `write` cut short: the WAL's deletion is its commit, so a staged copy
/// beside a WAL never happened and one without it is moved into place.
fn recover(path: &Path) -> io::Result<()> {
    let staged = staged_path(path);
    if !staged.try_exists()? {
        return Ok(());
    }
    if wal_path(path).try_exists()? {
        let _ = std::fs::remove_file(&staged);
        return Ok(());
    }
    std::fs::rename(&staged, path)
}

fn file_stamp(path: &Path) -> Option<Stamp> {
    std::fs::metadata(path)
        .and_then(|m| Ok((m.modified()?, m.len())))
        .ok()
}

fn replay_stamp(path: &Path) -> FileStamp {
    FileStamp {
        json: file_stamp(path),
        wal: file_stamp(&wal_path(path)),
    }
}
/// Plays handed over to be saved and not yet in the file, which reads take
/// in too; taken and put back only under `FILE`, never held across a write,
/// so the UI thread hands over without waiting on the disk.
static UNSAVED: LazyLock<Mutex<Plays>> = LazyLock::new(Default::default);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Tally {
    plays: u32,
    ms: u64,
}

impl Tally {
    fn add(&mut self, other: Self) {
        self.plays = self.plays.saturating_add(other.plays);
        self.ms = self.ms.saturating_add(other.ms);
    }
}

fn hours_empty(hours: &[Tally; 24]) -> bool {
    hours.iter().all(|t| *t == Tally::default())
}

/// Reads either a JSON array (up to 24 tallies) or a sparse map `{"0": Tally, ...}`.
fn hours_array<'de, D: serde::Deserializer<'de>>(d: D) -> Result<[Tally; 24], D::Error> {
    struct HoursVisitor;

    impl<'de> serde::de::Visitor<'de> for HoursVisitor {
        type Value = [Tally; 24];

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an array or map of hourly tallies")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let mut out = [Tally::default(); 24];
            let mut idx = 0;
            while let Some(raw) = seq.next_element::<Box<serde_json::value::RawValue>>()? {
                if idx < 24
                    && let Ok(tally) = serde_json::from_str::<Tally>(raw.get())
                {
                    out[idx] = tally;
                }
                idx += 1;
            }
            Ok(out)
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut out = [Tally::default(); 24];
            while let Some((key, raw)) =
                map.next_entry::<String, Box<serde_json::value::RawValue>>()?
            {
                if let Ok(hour) = key.parse::<usize>()
                    && hour < 24
                    && let Ok(tally) = serde_json::from_str::<Tally>(raw.get())
                {
                    out[hour] = tally;
                }
            }
            Ok(out)
        }

        fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
            Ok([Tally::default(); 24])
        }

        fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
            Ok([Tally::default(); 24])
        }

        fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
            Ok([Tally::default(); 24])
        }

        fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
            Ok([Tally::default(); 24])
        }

        fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
            Ok([Tally::default(); 24])
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok([Tally::default(); 24])
        }
    }

    d.deserialize_any(HoursVisitor)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct MonthPlays {
    month: ReplayMonth,
    songs: HashMap<String, Tally>,
    /// Songs since dropped included.
    total: Tally,
    /// Plays and time by day of the month (1..=31); empty in older files.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    days: HashMap<u8, Tally>,
    /// Plays and time by hour of the day (0..24); zeroed in older files.
    #[serde(
        default,
        deserialize_with = "hours_array",
        skip_serializing_if = "hours_empty"
    )]
    hours: [Tally; 24],
}

impl MonthPlays {
    fn new(month: ReplayMonth) -> Self {
        Self {
            month,
            songs: HashMap::new(),
            total: Tally::default(),
            days: HashMap::new(),
            hours: [Tally::default(); 24],
        }
    }

    fn add_day_hour(&mut self, day: Option<u8>, hour: Option<u8>, tally: Tally) {
        if tally == Tally::default() {
            return;
        }
        if let Some(day) = day.filter(|&d| (1..=31).contains(&d)) {
            self.days.entry(day).or_default().add(tally);
        }
        if let Some(hour) = hour.filter(|&h| h < 24) {
            self.hours[usize::from(hour)].add(tally);
        }
    }
}

/// One day's plays by song, keyed by Julian day.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct DayPlays {
    day: i32,
    #[serde(default)]
    songs: HashMap<String, Tally>,
    #[serde(default)]
    total: Tally,
}

/// A contiguous span of imported plays from one source, used to skip repeats.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportSpan {
    pub source: HistorySource,
    pub from: i64,
    pub to: i64,
}

/// Each month's plays of each song, newest month first, and those songs.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Replay {
    months: Vec<MonthPlays>,
    /// Newest first, within `DAYS_KEPT` of the latest play.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    daily: Vec<DayPlays>,
    tracks: HashMap<String, Track>,
    /// Resolved artist portrait URLs keyed by channel ID so Replay works offline.
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    artist_thumbnails: HashMap<String, String>,
    /// Earliest Unix timestamp of Lily's own plays; `None` before the first.
    #[serde(skip_serializing_if = "Option::is_none")]
    since: Option<i64>,
    /// Spans already imported, kept even when empty so pre-import files stay distinct.
    imports: Vec<ImportSpan>,
    /// Bumped on import, clear/reset, rollover eviction and artist portrait updates.
    #[serde(skip)]
    bulk_revision: u64,
    /// Bumped on live plays and bulk mutations.
    #[serde(skip)]
    live_revision: u64,
}

impl PartialEq for Replay {
    fn eq(&self, other: &Self) -> bool {
        self.months == other.months
            && self.daily == other.daily
            && self.tracks == other.tracks
            && self.artist_thumbnails == other.artist_thumbnails
            && self.since == other.since
            && self.imports == other.imports
    }
}

impl<'de> Deserialize<'de> for Replay {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Stored {
            months: Vec<MonthPlays>,
            daily: Vec<DayPlays>,
            tracks: HashMap<String, Track>,
            #[serde(alias = "artistThumbnails")]
            artist_thumbnails: HashMap<String, String>,
            since: Option<i64>,
            imports: Option<Vec<ImportSpan>>,
        }

        // A struct reads from an array too, and an empty one would wipe Replay.
        struct Object;

        impl<'de> serde::de::Visitor<'de> for Object {
            type Value = Stored;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a Replay object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Stored, A::Error> {
                Stored::deserialize(serde::de::value::MapAccessDeserializer::new(map))
            }
        }

        let mut stored = deserializer.deserialize_map(Object)?;
        // Backups can hold anything, and the rest expects real dates, newest first.
        stored.months.retain(|m| (1..=12).contains(&m.month.month));
        for month in &mut stored.months {
            month.days.retain(|day, _| (1..=31).contains(day));
        }
        stored.months.sort_by_key(|m| Reverse(m.month));
        stored.months.dedup_by_key(|m| m.month);
        stored.months.truncate(MONTHS_KEPT);
        stored
            .daily
            .retain(|d| time::Date::from_julian_day(d.day).is_ok());
        stored.daily.sort_by_key(|d| Reverse(d.day));
        stored.daily.dedup_by_key(|d| d.day);
        // Files from before imports held only Lily's own plays, starting with the oldest month.
        let legacy_since = if stored.imports.is_none() {
            stored
                .months
                .last()
                .and_then(|m| month_start_ts(m.month, local_offset()))
        } else {
            None
        };
        let mut replay = Self {
            months: stored.months,
            daily: stored.daily,
            tracks: stored.tracks,
            artist_thumbnails: HashMap::new(),
            since: stored.since.or(legacy_since),
            imports: stored.imports.unwrap_or_default(),
            bulk_revision: 0,
            live_revision: 0,
        };
        if !stored.artist_thumbnails.is_empty() {
            replay.store_artist_thumbnails(&stored.artist_thumbnails);
            replay.bulk_revision = 0;
        }
        Ok(replay)
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct DayBucket {
    total: Tally,
    songs: HashMap<String, Tally>,
}

impl DayBucket {
    fn add(&mut self, tally: Tally, id: Option<&str>) {
        self.total.add(tally);
        if let Some(id) = id {
            match self.songs.get_mut(id) {
                Some(kept) => kept.add(tally),
                None => {
                    self.songs.insert(id.to_owned(), tally);
                }
            }
        }
    }
}

/// Plays since the last save, held on the UI thread.
#[derive(Debug, Default)]
pub struct Plays {
    heard: HashMap<ReplayMonth, HashMap<String, Tally>>,
    days: HashMap<ReplayMonth, HashMap<u8, Tally>>,
    hours: HashMap<ReplayMonth, [Tally; 24]>,
    daily: HashMap<i32, DayBucket>,
    tracks: HashMap<String, Track>,
    since: Option<i64>,
}

// Wire form for `replay.wal` lines (`ReplayMonth` is a struct, so it encodes as pairs in JSON).
#[derive(Serialize)]
struct PlaysRef<'a> {
    heard: Vec<(&'a ReplayMonth, &'a HashMap<String, Tally>)>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    days: Vec<(&'a ReplayMonth, &'a HashMap<u8, Tally>)>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    hours: Vec<(&'a ReplayMonth, &'a [Tally; 24])>,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    daily: &'a HashMap<i32, DayBucket>,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    tracks: &'a HashMap<String, Track>,
    #[serde(skip_serializing_if = "Option::is_none")]
    since: Option<i64>,
}

#[derive(Deserialize)]
struct PlaysOwned {
    #[serde(default)]
    heard: Vec<(ReplayMonth, HashMap<String, Tally>)>,
    #[serde(default)]
    days: Vec<(ReplayMonth, HashMap<u8, Tally>)>,
    #[serde(default)]
    hours: Vec<(ReplayMonth, [Tally; 24])>,
    #[serde(default)]
    daily: HashMap<i32, DayBucket>,
    #[serde(default)]
    tracks: HashMap<String, Track>,
    #[serde(default)]
    since: Option<i64>,
}

impl Serialize for Plays {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        PlaysRef {
            heard: self.heard.iter().collect(),
            days: self.days.iter().collect(),
            hours: self.hours.iter().collect(),
            daily: &self.daily,
            tracks: &self.tracks,
            since: self.since,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Plays {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let owned = PlaysOwned::deserialize(deserializer)?;
        Ok(Self {
            heard: owned.heard.into_iter().collect(),
            days: owned.days.into_iter().collect(),
            hours: owned.hours.into_iter().collect(),
            daily: owned.daily,
            tracks: owned.tracks,
            since: owned.since,
        })
    }
}

/// Most played first, ties going to the longer heard.
#[derive(Debug, Clone, Default)]
pub struct Summary {
    pub minutes: u64,
    pub plays: u64,
    pub songs: Vec<Track>,
    /// Artist portraits when known, filled in lazily on Replay.
    pub artists: Vec<Card>,
    pub albums: Vec<Card>,
    /// A day range reaching past the days kept by song: only `minutes` holds.
    pub partial: bool,
}

/// One artist's plays across every month kept.
#[derive(Debug, Clone, PartialEq)]
pub struct ReplayArtist {
    pub minutes: u64,
    pub plays: u64,
    /// From 1 among artists with an ID, as Replay's top artists rank them.
    pub rank: usize,
    /// Most played first.
    pub songs: Vec<Track>,
}

/// A song that has crossed a play-count milestone.
#[derive(Debug, Clone, PartialEq)]
pub struct MilestoneSong {
    pub track: Track,
    /// The milestone step reached, not the raw play count.
    pub plays: u32,
}

/// One calendar year's most-played artist.
#[derive(Debug, Clone, PartialEq)]
pub struct MilestoneYear {
    pub year: i32,
    pub artist: Card,
}

/// Listening milestones across every month Replay keeps.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Milestones {
    /// Hours step reached, or `None` before the first step (10 h).
    pub hours: Option<u64>,
    /// Consecutive days listened up to today (or yesterday before today's first play).
    pub streak: u32,
    pub longest_streak: u32,
    /// Most played first.
    pub songs: Vec<MilestoneSong>,
    /// The latest month's top artist and how many months in a row they've topped, from 2.
    pub artist_run: Option<(String, u32)>,
    /// Each year's top artist, newest first.
    pub top_artists: Vec<MilestoneYear>,
}

/// A period's charts and change, read in one pass over the months.
#[derive(Debug, Clone, Copy)]
pub struct PeriodTimes {
    /// Midnight first; all zero for plays from before hours were tracked.
    pub hours: [u64; 24],
    /// Monday first, from the days kept.
    pub week: [u64; 7],
    /// Against as many whole days just before, with that count of days.
    pub change: Option<(f64, u32)>,
}

fn path() -> PathBuf {
    data_dir().join("replay.json")
}

fn millis(heard: Duration) -> u64 {
    u64::try_from(heard.as_millis()).unwrap_or(u64::MAX)
}

/// Rounded, and never none once anything was heard.
fn minutes(ms: u64) -> u64 {
    if ms == 0 {
        0
    } else {
        (ms.saturating_add(30_000) / 60_000).max(1)
    }
}

fn local_offset() -> time::UtcOffset {
    time::OffsetDateTime::now_local()
        .map(time::OffsetDateTime::offset)
        .unwrap_or(time::UtcOffset::UTC)
}

fn today_jd() -> i32 {
    time::OffsetDateTime::now_local()
        .unwrap_or_else(|_| time::OffsetDateTime::now_utc())
        .date()
        .to_julian_day()
}

/// The offset this PC's zone had at `dt`, so imported summer plays get summer time.
pub fn local_offset_at(dt: time::OffsetDateTime) -> time::UtcOffset {
    time::UtcOffset::local_offset_at(dt).unwrap_or_else(|_| local_offset())
}

// Gives the offset at each instant; tests pin it, the app passes `local_offset_at`.
type OffsetAt = fn(time::OffsetDateTime) -> time::UtcOffset;

// Caches UTC offsets by hour with a single-slot hot path for monotonic play streams.
#[derive(Default)]
struct OffsetCache {
    last: Option<(i64, time::UtcOffset)>,
    map: HashMap<i64, time::UtcOffset>,
}

impl OffsetCache {
    fn local_time(&mut self, at: i64, offset_at: OffsetAt) -> Option<time::OffsetDateTime> {
        let dt = time::OffsetDateTime::from_unix_timestamp(at).ok()?;
        let hour = at.div_euclid(3600);
        let offset = if let Some((last_hour, last_offset)) = self.last
            && last_hour == hour
        {
            last_offset
        } else {
            let resolved = *self.map.entry(hour).or_insert_with(|| offset_at(dt));
            self.last = Some((hour, resolved));
            resolved
        };
        Some(dt.to_offset(offset))
    }
}

fn month_of(dt: time::OffsetDateTime) -> ReplayMonth {
    ReplayMonth::from(dt.date())
}

/// The first day of the oldest month Replay keeps.
pub fn oldest_kept_date(today: time::Date) -> time::Date {
    let total_months = today.year() * 12 + i32::from(u8::from(today.month()) - 1);
    let oldest_total = total_months - (MONTHS_KEPT as i32 - 1);
    let year = oldest_total.div_euclid(12);
    let month = time::Month::try_from((oldest_total.rem_euclid(12) + 1) as u8)
        .expect("rem_euclid(12) + 1 is always 1..=12");
    time::Date::from_calendar_date(year, month, 1).expect("day 1 is valid in every month")
}

fn month_start_ts(month: ReplayMonth, offset: time::UtcOffset) -> Option<i64> {
    let m = time::Month::try_from(month.month).ok()?;
    let date = time::Date::from_calendar_date(month.year, m, 1).ok()?;
    Some(date.midnight().assume_offset(offset).unix_timestamp())
}

fn step_u32(value: u32, steps: &[u32]) -> Option<u32> {
    steps.iter().copied().rfind(|&s| s <= value)
}

fn step_u64(value: u64, steps: &[u64]) -> Option<u64> {
    steps.iter().copied().rfind(|&s| s <= value)
}

impl Plays {
    pub fn is_empty(&self) -> bool {
        self.heard.is_empty()
    }

    /// A play once it counts, with what was heard of it by then.
    #[cfg(test)]
    pub fn count(&mut self, track: &Track, month: ReplayMonth, heard: Duration) {
        let tally = Tally {
            plays: 1,
            ms: millis(heard),
        };
        self.add(&track.id, month, tally, None, None, None);
        self.tracks.insert(track.id.clone(), track.clone());
    }

    /// Like `count`, also recording the day, hour and timestamp of `when`.
    pub fn count_at(&mut self, track: &Track, heard: Duration, when: time::OffsetDateTime) {
        let month = month_of(when);
        let tally = Tally {
            plays: 1,
            ms: millis(heard),
        };
        self.add(
            &track.id,
            month,
            tally,
            Some(when.day()),
            Some(when.hour()),
            Some(when.date().to_julian_day()),
        );
        self.tracks.insert(track.id.clone(), track.clone());
        let ts = when.unix_timestamp();
        self.since = Some(self.since.map_or(ts, |s| s.min(ts)));
    }

    /// Time heard of a play already counted.
    #[cfg(test)]
    pub fn heard(&mut self, id: &str, month: ReplayMonth, heard: Duration) {
        let tally = Tally {
            plays: 0,
            ms: millis(heard),
        };
        self.add(id, month, tally, None, None, None);
    }

    /// A song's plays and milliseconds on `day` so far.
    #[cfg(test)]
    pub fn on_day(&self, id: &str, day: time::Date) -> Option<(u32, u64)> {
        let tally = self.daily.get(&day.to_julian_day())?.songs.get(id)?;
        Some((tally.plays, tally.ms))
    }

    /// Like `heard`, also attributing the extra time to `when`'s day and hour.
    pub fn heard_at(&mut self, id: &str, heard: Duration, when: time::OffsetDateTime) {
        let month = month_of(when);
        let tally = Tally {
            plays: 0,
            ms: millis(heard),
        };
        self.add(
            id,
            month,
            tally,
            Some(when.day()),
            Some(when.hour()),
            Some(when.date().to_julian_day()),
        );
    }

    fn add(
        &mut self,
        id: &str,
        month: ReplayMonth,
        tally: Tally,
        day: Option<u8>,
        hour: Option<u8>,
        julian_day: Option<i32>,
    ) {
        let songs = self.heard.entry(month).or_default();
        match songs.get_mut(id) {
            Some(kept) => kept.add(tally),
            None => {
                songs.insert(id.to_owned(), tally);
            }
        }
        if let Some(day) = day.filter(|&d| (1..=31).contains(&d)) {
            self.days
                .entry(month)
                .or_default()
                .entry(day)
                .or_default()
                .add(tally);
        }
        if let Some(hour) = hour.filter(|&h| h < 24) {
            self.hours.entry(month).or_insert([Tally::default(); 24])[usize::from(hour)].add(tally);
        }
        if tally != Tally::default()
            && let Some(jd) = julian_day
        {
            self.daily.entry(jd).or_default().add(tally, Some(id));
        }
    }

    /// Plays from before these, whose songs' details give way to these'.
    fn absorb(&mut self, earlier: Self) {
        if let Some(theirs) = earlier.since {
            self.since = Some(self.since.map_or(theirs, |s| s.min(theirs)));
        }
        for (month, songs) in earlier.heard {
            for (id, tally) in songs {
                self.add(&id, month, tally, None, None, None);
            }
        }
        for (month, days) in earlier.days {
            let entry = self.days.entry(month).or_default();
            for (day, tally) in days {
                entry.entry(day).or_default().add(tally);
            }
        }
        for (month, hours) in earlier.hours {
            let entry = self.hours.entry(month).or_insert([Tally::default(); 24]);
            for (dst, src) in entry.iter_mut().zip(hours) {
                dst.add(src);
            }
        }
        for (jd, earlier_bucket) in earlier.daily {
            let bucket = self.daily.entry(jd).or_default();
            bucket.total.add(earlier_bucket.total);
            for (id, tally) in earlier_bucket.songs {
                bucket.songs.entry(id).or_default().add(tally);
            }
        }
        for (id, track) in earlier.tracks {
            self.tracks.entry(id).or_insert(track);
        }
    }
}

impl Replay {
    /// As saved, with the plays handed over merged in.
    pub fn load() -> io::Result<Self> {
        load(&path())
    }

    /// Like `load`, but a file that won't read is an error, so a backup never holds an empty Replay.
    pub fn load_strict() -> io::Result<Self> {
        load_strict(&path())
    }

    /// One artist's plays, or `None` if never heard.
    pub fn artist_stats(id: &str, name: &str, top: usize) -> io::Result<Option<ReplayArtist>> {
        artist_stats(&path(), id, name, top)
    }

    /// Frees the copy `artist_stats` keeps; the next call reads the file again.
    /// Skipped while a save holds the file, so the UI thread never waits on the disk.
    pub fn drop_cached() {
        if let Ok(mut file) = FILE.try_lock() {
            file.take();
        }
    }

    /// Drops the plays handed over and puts `backup` in the file's place.
    pub fn restore(backup: &Self) -> io::Result<()> {
        restore(&path(), backup)
    }

    /// Hands `plays` over for `save`; reads count them from now on.
    pub fn hand_over(plays: Plays) {
        if plays.is_empty() {
            return;
        }
        let mut unsaved = lock(&UNSAVED);
        let mut plays = plays;
        plays.absorb(std::mem::take(&mut *unsaved));
        *unsaved = plays;
    }

    /// Writes the plays handed over into the file; an error leaves the file
    /// as it was and keeps them for the next save.
    pub fn save() -> io::Result<()> {
        save(&path())
    }

    /// Saves and leaves no WAL behind, so older builds, which never read it, see every play.
    pub fn save_and_fold() -> io::Result<()> {
        store(&path(), true)
    }

    /// Merges an imported history into `replay.json` atomically; returns whether anything was new.
    pub fn save_import(
        history: &ListeningHistory,
        found: &HashMap<SongKey, Track>,
        offset_at: OffsetAt,
    ) -> io::Result<bool> {
        save_import(&path(), history, found, offset_at)
    }

    /// Persists resolved artist portraits to `replay.json`; returns whether anything changed.
    pub fn save_artist_thumbnails(entries: &HashMap<String, String>) -> io::Result<bool> {
        save_artist_thumbnails(&path(), entries)
    }

    /// Forgets every play, those handed over too, once any save has written.
    pub fn clear() -> io::Result<()> {
        clear(&path())
    }

    pub fn is_empty(&self) -> bool {
        self.months.is_empty()
    }

    pub fn bulk_revision(&self) -> u64 {
        self.bulk_revision
    }

    pub fn live_revision(&self) -> u64 {
        self.live_revision
    }

    #[cfg(test)]
    pub fn artist_thumbnail(&self, id: &str) -> Option<&str> {
        self.artist_thumbnails.get(id).map(String::as_str)
    }

    /// Saves validated artist portraits and enforces the cap; returns whether anything changed.
    pub fn store_artist_thumbnails(&mut self, entries: &HashMap<String, String>) -> bool {
        let mut updates: Vec<(String, String)> = Vec::new();
        for (id, raw) in entries {
            if id.is_empty() || !api::id_chars(id) {
                continue;
            }
            let Some(url) = api::allowed_portrait(raw) else {
                continue;
            };
            if self.artist_thumbnails.get(id).map(String::as_str) != Some(url.as_str()) {
                updates.push((id.clone(), url));
            }
        }
        if updates.is_empty() {
            return false;
        }
        let before = (self.artist_thumbnails.len() >= ARTIST_THUMBNAIL_LIMIT)
            .then(|| self.artist_thumbnails.clone());
        let mut fresh = HashSet::with_capacity(updates.len());
        for (id, url) in updates {
            fresh.insert(id.clone());
            self.artist_thumbnails.insert(id, url);
        }
        if self.artist_thumbnails.len() > ARTIST_THUMBNAIL_LIMIT {
            self.trim_artist_thumbnails(&fresh);
        }
        let changed = before.is_none_or(|prev| prev != self.artist_thumbnails);
        if changed {
            self.bulk_revision = self.bulk_revision.wrapping_add(1);
        }
        changed
    }

    fn trim_artist_thumbnails(&mut self, fresh: &HashSet<String>) {
        if self.artist_thumbnails.len() <= ARTIST_THUMBNAIL_LIMIT {
            return;
        }
        let mut plays_by_artist: HashMap<&str, u64> =
            HashMap::with_capacity(self.artist_thumbnails.len());
        let song_plays = self.plays_by_id();
        for (song_id, track) in &self.tracks {
            let count = u64::from(
                song_plays
                    .get(song_id.as_str())
                    .copied()
                    .unwrap_or(0)
                    .max(1),
            );
            for artist in &track.artists {
                if let Some(id) = artist.id.as_deref() {
                    let entry = plays_by_artist.entry(id).or_insert(0);
                    *entry = entry.saturating_add(count);
                }
            }
        }
        // Evict unreferenced artists first, then lowest-play artists, keeping top artists cached.
        let excess = self.artist_thumbnails.len() - ARTIST_THUMBNAIL_LIMIT;
        let mut ordered: Vec<(bool, u64, bool, String)> = self
            .artist_thumbnails
            .keys()
            .map(|id| {
                let plays = plays_by_artist.get(id.as_str()).copied().unwrap_or(0);
                (plays > 0, plays, fresh.contains(id), id.clone())
            })
            .collect();
        ordered.select_nth_unstable(excess);
        for (_, _, _, id) in ordered.into_iter().take(excess) {
            self.artist_thumbnails.remove(&id);
        }
    }

    #[cfg(test)]
    pub fn since(&self) -> Option<i64> {
        self.since
    }

    /// Records one Lily play with its day, hour and `since` timestamp.
    #[cfg(test)]
    pub fn record(&mut self, track: &Track, heard: Duration, when: time::OffsetDateTime) -> bool {
        self.record_at(track, 1, heard, when)
    }

    /// Records `plays` (0 adds time to an already-counted month) with day, hour and `since`.
    #[cfg(test)]
    pub fn record_at(
        &mut self,
        track: &Track,
        plays: u32,
        heard: Duration,
        when: time::OffsetDateTime,
    ) -> bool {
        let tally = Tally {
            plays,
            ms: millis(heard),
        };
        let changed = self.add(
            &track.id,
            Some(track),
            month_of(when),
            tally,
            Some(when.day()),
            Some(when.hour()),
        );
        if changed {
            let ts = when.unix_timestamp();
            self.since = Some(self.since.map_or(ts, |s| s.min(ts)));
            let songs = HashMap::from([(track.id.clone(), tally)]);
            let day = when.date().to_julian_day();
            self.add_day(day, today_jd(), tally, &songs, |_| Some(track));
        }
        changed
    }

    /// The oldest month first, as a newer one could push it out.
    fn merge(&mut self, plays: &Plays) {
        if let Some(theirs) = plays.since {
            self.since = Some(self.since.map_or(theirs, |s| s.min(theirs)));
        }
        let mut months: Vec<_> = plays.heard.iter().collect();
        months.sort_unstable_by_key(|(month, _)| **month);
        for (&month, songs) in months {
            for (id, &tally) in songs {
                self.add(id, plays.tracks.get(id), month, tally, None, None);
            }
        }
        for (&month, days) in &plays.days {
            if let Some(entry) = self.months.iter_mut().find(|m| m.month == month) {
                for (&day, &tally) in days {
                    entry.add_day_hour(Some(day), None, tally);
                }
            }
        }
        for (&month, hours) in &plays.hours {
            if let Some(entry) = self.months.iter_mut().find(|m| m.month == month) {
                for (hour, &tally) in hours.iter().enumerate() {
                    entry.add_day_hour(None, Some(hour as u8), tally);
                }
            }
        }
        // Newest first so the window moves once; a day whose month went has no total to match.
        let today = today_jd();
        let mut daily: Vec<_> = plays.daily.iter().collect();
        daily.sort_unstable_by(|(a, _), (b, _)| b.cmp(a));
        for (&jd, bucket) in daily {
            let Ok(date) = time::Date::from_julian_day(jd) else {
                continue;
            };
            let month = ReplayMonth::from(date);
            if self.months.iter().any(|m| m.month == month) {
                self.add_day(jd, today, bucket.total, &bucket.songs, |id| {
                    plays.tracks.get(id)
                });
            }
        }
    }

    /// Like `month_index`, deferring `tracks` pruning to a single end-of-import sweep.
    fn month_index_deferred(&mut self, month: ReplayMonth, making: bool) -> Option<usize> {
        if let Some(at) = self.months.iter().position(|m| m.month == month) {
            return Some(at);
        }
        if !making {
            return None;
        }
        let at = (self.months.iter().position(|m| m.month < month)).unwrap_or(self.months.len());
        self.months.insert(at, MonthPlays::new(month));
        if self.months.len() > MONTHS_KEPT {
            self.months.pop();
            self.bulk_revision = self.bulk_revision.wrapping_add(1);
        }
        (at < self.months.len()).then_some(at)
    }

    fn sweep_unheld_tracks(&mut self) {
        let mut held: HashSet<&str> = HashSet::with_capacity(self.tracks.len());
        for month in &self.months {
            held.extend(month.songs.keys().map(String::as_str));
        }
        for day in &self.daily {
            held.extend(day.songs.keys().map(String::as_str));
        }
        self.tracks.retain(|id, _| held.contains(id.as_str()));
    }

    /// Finds `month`, or inserts it if `making` and within `MONTHS_KEPT`.
    fn month_index(&mut self, month: ReplayMonth, making: bool) -> Option<usize> {
        if let Some(at) = self.months.iter().position(|m| m.month == month) {
            return Some(at);
        }
        if !making {
            return None;
        }
        // A clock set back can bring an earlier month.
        let at = (self.months.iter().position(|m| m.month < month)).unwrap_or(self.months.len());
        self.months.insert(at, MonthPlays::new(month));
        if self.months.len() > MONTHS_KEPT
            && let Some(oldest) = self.months.pop()
        {
            for id in oldest.songs.keys() {
                self.forget_unheld(id);
            }
            self.bulk_revision = self.bulk_revision.wrapping_add(1);
        }
        (at < self.months.len()).then_some(at)
    }

    /// Time alone joins only a month already held; returns whether anything changed.
    fn add(
        &mut self,
        id: &str,
        track: Option<&Track>,
        month: ReplayMonth,
        tally: Tally,
        day: Option<u8>,
        hour: Option<u8>,
    ) -> bool {
        if tally == Tally::default() {
            return false;
        }
        let Some(at) = self.month_index(month, tally.plays > 0) else {
            return false;
        };
        let entry = &mut self.months[at];
        entry.total.add(tally);
        entry.add_day_hour(day, hour, tally);
        let mut dropped = None;
        match entry.songs.get_mut(id) {
            Some(kept) => kept.add(tally),
            // A dropped song's time counts in the total, day and hour alone.
            None if tally.plays == 0 => {
                self.live_revision = self.live_revision.wrapping_add(1);
                return true;
            }
            None => {
                entry.songs.insert(id.to_owned(), tally);
                if entry.songs.len() > SONGS_PER_MONTH {
                    dropped = least_played(&entry.songs, id);
                    if let Some(least) = &dropped {
                        entry.songs.remove(least);
                    }
                }
            }
        }
        if let Some(track) = track {
            keep_track(&mut self.tracks, id, track);
        }
        if let Some(least) = dropped {
            self.forget_unheld(&least);
        }
        self.live_revision = self.live_revision.wrapping_add(1);
        true
    }

    /// Days past `today` are a clock or import gone wrong, so they neither join
    /// nor move the window, which would push every real day out.
    fn add_day<'a>(
        &mut self,
        day: i32,
        today: i32,
        total: Tally,
        songs: &HashMap<String, Tally>,
        mut track_of: impl FnMut(&str) -> Option<&'a Track>,
    ) {
        // A day's slack for a change of time zone.
        let latest = today + 1;
        if total == Tally::default() || day > latest {
            return;
        }
        let newest = (self.daily.iter().map(|d| d.day))
            .find(|&d| d <= latest)
            .map_or(day, |d| d.max(day));
        let oldest = newest - DAYS_KEPT as i32;
        if day <= oldest {
            return;
        }
        let at = if let Some(found) = self.daily.iter().position(|d| d.day == day) {
            found
        } else {
            let pos = self
                .daily
                .iter()
                .position(|d| d.day < day)
                .unwrap_or(self.daily.len());
            self.daily.insert(
                pos,
                DayPlays {
                    day,
                    songs: HashMap::new(),
                    total: Tally::default(),
                },
            );
            pos
        };
        let kept = &mut self.daily[at];
        kept.total.add(total);
        let mut dropped = Vec::new();
        for (id, &tally) in songs {
            if tally == Tally::default() {
                continue;
            }
            let track = track_of(id);
            if let Some(sum) = kept.songs.get_mut(id) {
                sum.add(tally);
            } else if tally.plays > 0 && (track.is_some() || self.tracks.contains_key(id)) {
                kept.songs.insert(id.clone(), tally);
                if kept.songs.len() > SONGS_PER_DAY
                    && let Some(least) = least_played(&kept.songs, id)
                {
                    kept.songs.remove(&least);
                    dropped.push(least);
                }
            } else {
                continue;
            }
            if let Some(track) = track {
                keep_track(&mut self.tracks, id, track);
            }
        }
        for id in dropped {
            self.forget_unheld(&id);
        }
        while self.daily.last().is_some_and(|d| d.day <= oldest) {
            if let Some(dropped) = self.daily.pop() {
                for id in dropped.songs.keys() {
                    self.forget_unheld(id);
                }
            }
        }
    }

    fn forget_unheld(&mut self, id: &str) {
        if !self.months.iter().any(|m| m.songs.contains_key(id))
            && !self.daily.iter().any(|d| d.songs.contains_key(id))
        {
            self.tracks.remove(id);
        }
    }

    /// This month, its year and all time, then earlier months and years
    /// with plays, newest first.
    pub fn periods(&self, now: ReplayMonth) -> Vec<ReplayPeriod> {
        let mut earlier: Vec<ReplayMonth> = (self.months.iter().map(|m| m.month))
            .filter(|&m| m != now)
            .collect();
        earlier.sort_unstable_by(|a, b| b.cmp(a));
        let mut years: Vec<i32> = (earlier.iter().map(|m| m.year))
            .filter(|&y| y != now.year)
            .collect();
        years.dedup();
        let current = [
            ReplayPeriod::Month(now),
            ReplayPeriod::Year(now.year),
            ReplayPeriod::AllTime,
        ];
        let earlier = earlier.into_iter().take(MONTHS_OFFERED);
        (current.into_iter())
            .chain(earlier.map(ReplayPeriod::Month))
            .chain(years.into_iter().map(ReplayPeriod::Year))
            .collect()
    }

    /// Each list holds `top` at most.
    pub fn summary(&self, period: ReplayPeriod, top: usize) -> Summary {
        if let ReplayPeriod::Days(days) = period {
            return self.summary_days(days, top);
        }
        let (songs, total) = self.songs_of(period);
        self.build_summary(&songs, total, top)
    }

    fn songs_of(&self, period: ReplayPeriod) -> (SongTallies<'_>, Tally) {
        let mut total = Tally::default();
        let mut first: Option<&HashMap<String, Tally>> = None;
        let mut estimated = 0usize;
        for month in self.months.iter().filter(|m| period.contains(m.month)) {
            total.add(month.total);
            estimated += month.songs.len();
            if first.is_none() && !month.songs.is_empty() {
                first = Some(&month.songs);
            }
        }
        // Single-month views borrow the month's song map directly with zero allocation.
        if let Some(only) = first
            && estimated == only.len()
        {
            return (SongTallies::Single(only), total);
        }
        let mut songs: HashMap<&str, Tally> =
            HashMap::with_capacity(estimated.min(self.tracks.len()));
        for month in self.months.iter().filter(|m| period.contains(m.month)) {
            for (id, &tally) in &month.songs {
                songs.entry(id.as_str()).or_default().add(tally);
            }
        }
        (SongTallies::Merged(songs), total)
    }

    fn build_summary(&self, songs: &SongTallies<'_>, total: Tally, top: usize) -> Summary {
        let mut heard = Vec::with_capacity(songs.len());
        // By name, as some rows lack an ID, taking the strongest song's ID deterministically.
        let mut artists: HashMap<String, ArtistEntry<'_>> =
            HashMap::with_capacity(songs.len().min(512));
        let mut albums: HashMap<&str, (&Track, Tally)> =
            HashMap::with_capacity(songs.len().min(512));
        let mut scratch = String::new();
        songs.for_each(|id, tally| {
            let Some(track) = self.tracks.get(id) else {
                return;
            };
            heard.push((track, tally));
            add_artists(&mut artists, track, tally, &mut scratch);
            if let Some(album) = track.album_id() {
                let (_, sum) = albums.entry(album).or_insert((track, Tally::default()));
                sum.add(tally);
            }
        });
        let songs = ranked(heard, top, |t| (&t.title, &t.id));
        let artist_items: Vec<(&ArtistEntry<'_>, Tally)> = artists
            .values()
            .filter(|entry| entry.id.is_some())
            .map(|entry| (entry, entry.tally))
            .collect();
        let artists = ranked(artist_items, top, |a| (a.name, a.id.unwrap_or("")));
        let albums = ranked(albums.into_values().collect(), top, |t| {
            (t.album_name(), t.album_id().unwrap_or(""))
        });
        Summary {
            minutes: minutes(total.ms),
            plays: total.plays.into(),
            songs: songs.into_iter().map(|(t, _)| t.clone()).collect(),
            artists: artists
                .into_iter()
                .filter_map(|(entry, tally)| {
                    let id = entry.id?;
                    Some(Card {
                        subtitle: api::plays(tally.plays.into()),
                        thumb: self.artist_thumbnails.get(id).cloned(),
                        ..Card::bare(CardKind::Artist, id, entry.name)
                    })
                })
                .collect(),
            albums: (albums.into_iter())
                .map(|(track, tally)| Card {
                    subtitle: api::plays(tally.plays.into()),
                    thumb: (track.thumb.as_deref())
                        .map(|url| api::resize_thumb(url, api::CARD_THUMB)),
                    ..Card::bare(
                        CardKind::Album,
                        track.album_id().unwrap_or_default(),
                        track.album_name(),
                    )
                })
                .collect(),
            partial: false,
        }
    }

    /// Minutes alone, marked partial, unless every day's songs are still kept.
    fn summary_days(&self, days: ReplayDays, top: usize) -> Summary {
        let first = days.from().to_julian_day();
        let last = days.through().to_julian_day();
        let kept: HashMap<i32, &DayPlays> = (self.daily.iter())
            .filter(|day| (first..=last).contains(&day.day))
            .map(|day| (day.day, day))
            .collect();
        let mut total_ms = 0u64;
        let mut whole = true;
        let start_year = days.from().year();
        let start_month = u8::from(days.from().month());
        let end_year = days.through().year();
        let end_month = u8::from(days.through().month());
        let mut year = start_year;
        let mut month_num = start_month;
        let mut jd = first;
        while (year, month_num) <= (end_year, end_month) {
            let Ok(m) = time::Month::try_from(month_num) else {
                break;
            };
            let open = if (year, month_num) == (start_year, start_month) {
                days.from().day()
            } else {
                1
            };
            let close = if (year, month_num) == (end_year, end_month) {
                days.through().day()
            } else {
                m.length(year)
            };
            let key = ReplayMonth {
                year,
                month: month_num,
            };
            let month_days = self
                .months
                .iter()
                .find(|entry| entry.month == key)
                .map(|entry| &entry.days);
            for day in open..=close {
                let heard = month_days
                    .and_then(|d| d.get(&day).copied())
                    .unwrap_or_default();
                total_ms = total_ms.saturating_add(heard.ms);
                let kept_total = kept.get(&jd).map_or(Tally::default(), |d| d.total);
                if heard != kept_total {
                    whole = false;
                }
                jd += 1;
            }
            if month_num == 12 {
                year += 1;
                month_num = 1;
            } else {
                month_num += 1;
            }
        }
        if !whole {
            return Summary {
                minutes: minutes(total_ms),
                partial: true,
                ..Default::default()
            };
        }
        let mut songs: HashMap<&str, Tally> = HashMap::new();
        let mut total = Tally::default();
        for day in kept.values() {
            total.add(day.total);
            for (id, tally) in &day.songs {
                songs.entry(id.as_str()).or_default().add(*tally);
            }
        }
        self.build_summary(&SongTallies::Merged(songs), total, top)
    }

    /// By ID, else by name, as some rows lack an ID.
    fn artist(&self, id: &str, name: &str, top: usize) -> Option<ReplayArtist> {
        let (heard, _) = self.songs_of(ReplayPeriod::AllTime);
        let mut artists: HashMap<String, ArtistEntry<'_>> = HashMap::new();
        let mut scratch = String::new();
        heard.for_each(|song_id, tally| {
            if let Some(track) = self.tracks.get(song_id) {
                add_artists(&mut artists, track, tally, &mut scratch);
            }
        });
        let key = (!id.is_empty())
            .then(|| {
                artists
                    .iter()
                    .filter(|(_, entry)| entry.id == Some(id))
                    .max_by(|(ka, ea), (kb, eb)| ea.tally.cmp(&eb.tally).then_with(|| kb.cmp(ka)))
                    .map(|(k, _)| k.clone())
            })
            .flatten()
            .unwrap_or_else(|| name.to_lowercase());
        let mine = artists.get(&key)?;
        if mine.tally.plays == 0 {
            return None;
        }
        let mine_sort = (mine.name, mine.id.unwrap_or(""));
        let ahead = artists
            .iter()
            .filter(|(other_key, other)| {
                other_key.as_str() != key.as_str()
                    && other.id.is_some()
                    && match other.tally.cmp(&mine.tally) {
                        Ordering::Greater => true,
                        Ordering::Less => false,
                        Ordering::Equal => (other.name, other.id.unwrap_or("")) < mine_sort,
                    }
            })
            .count();
        let mut theirs: Vec<(&Track, Tally)> = Vec::new();
        heard.for_each(|song_id, tally| {
            let Some(track) = self.tracks.get(song_id) else {
                return;
            };
            if track.artists.iter().any(|a| eq_lowercased(&a.name, &key)) {
                theirs.push((track, tally));
            }
        });
        let songs = ranked(theirs, top, |t| (&t.title, &t.id))
            .into_iter()
            .map(|(t, _)| t.clone())
            .collect();
        Some(ReplayArtist {
            minutes: minutes(mine.tally.ms),
            plays: mine.tally.plays.into(),
            rank: ahead + 1,
            songs,
        })
    }

    /// Twelve, January first, with the time of songs since dropped.
    pub fn minutes_by_month(&self, year: i32) -> [u64; 12] {
        let mut ms = [0; 12];
        for month in self.months.iter().filter(|m| m.month.year == year) {
            // A file can hold a thirteenth.
            if let Some(kept) = ms.get_mut(usize::from(month.month.month).wrapping_sub(1)) {
                *kept += month.total.ms;
            }
        }
        ms.map(minutes)
    }

    /// Minutes by hour and by weekday, and the change against the days just before.
    pub fn period_times(&self, period: ReplayPeriod, now: time::OffsetDateTime) -> PeriodTimes {
        let mut hours = [0u64; 24];
        let mut week = [0u64; 7];
        // A day range counts only its own days; other periods take whole months.
        let range = match period {
            ReplayPeriod::Days(days) => Some((days.from(), days.through())),
            _ => None,
        };
        let window = self.change_window(period, now);
        let (mut before, mut during, mut whole) = (0u64, 0u64, true);
        for month in &self.months {
            let in_period = period.contains(month.month);
            if in_period {
                for (dst, src) in hours.iter_mut().zip(&month.hours) {
                    *dst = dst.saturating_add(src.ms);
                }
            }
            let year = month.month.year;
            let Ok(m) = time::Month::try_from(month.month.month) else {
                continue;
            };
            let (Ok(first), Ok(last)) = (
                time::Date::from_calendar_date(year, m, 1),
                time::Date::from_calendar_date(year, m, m.length(year)),
            ) else {
                continue;
            };
            let in_range = range.is_some_and(|(from, through)| first <= through && last >= from);
            let in_window =
                window.is_some_and(|(earlier, _, until)| first < until && last >= earlier);
            if !(in_period || in_range || in_window) {
                continue;
            }
            let mut kept = 0u64;
            for (&day, tally) in &month.days {
                kept = kept.saturating_add(tally.ms);
                let Ok(date) = time::Date::from_calendar_date(year, m, day) else {
                    continue;
                };
                if in_period
                    || range.is_some_and(|(from, through)| (from..=through).contains(&date))
                {
                    let at = &mut week[usize::from(date.weekday().number_days_from_monday())];
                    *at = at.saturating_add(tally.ms);
                }
                if let Some((earlier, start, until)) = window {
                    if (earlier..start).contains(&date) {
                        before = before.saturating_add(tally.ms);
                    } else if (start..until).contains(&date) {
                        during = during.saturating_add(tally.ms);
                    }
                }
            }
            // Time from before days were tracked would hide in the total.
            if in_window && kept < month.total.ms {
                whole = false;
            }
        }
        let change = window
            .filter(|_| whole && before >= CHANGE_MIN_MS && during > 0)
            .map(|(earlier, start, _)| {
                let days = (start - earlier).whole_days() as u32;
                ((during as f64 - before as f64) / before as f64, days)
            });
        PeriodTimes {
            hours: hours.map(minutes),
            week: week.map(minutes),
            change,
        }
    }

    /// `(earlier, start, until)`: the period's whole days up to yesterday and as many
    /// just before, when Lily's own plays cover them all, as imported spans can't prove it.
    fn change_window(
        &self,
        period: ReplayPeriod,
        now: time::OffsetDateTime,
    ) -> Option<(time::Date, time::Date, time::Date)> {
        let (start, end) = match period {
            ReplayPeriod::Month(month) => {
                let m = time::Month::try_from(month.month).ok()?;
                let start = time::Date::from_calendar_date(month.year, m, 1).ok()?;
                let length = time::Duration::days(m.length(month.year).into());
                (start, start.checked_add(length)?)
            }
            ReplayPeriod::Year(year) => (
                time::Date::from_calendar_date(year, time::Month::January, 1).ok()?,
                time::Date::from_calendar_date(year.checked_add(1)?, time::Month::January, 1)
                    .ok()?,
            ),
            ReplayPeriod::Days(days) => (days.from(), days.through().next_day()?),
            ReplayPeriod::AllTime => return None,
        };
        // Today isn't over yet, so it would read as a drop.
        let until = end.min(now.date());
        let days = (until - start).whole_days();
        if days < CHANGE_MIN_DAYS {
            return None;
        }
        let earlier = start.checked_sub(time::Duration::days(days))?;
        let opened = earlier
            .midnight()
            .assume_offset(now.offset())
            .unix_timestamp();
        // At the cap the oldest months went, and the earlier days with them.
        let gone = self.months.len() >= MONTHS_KEPT
            && self
                .months
                .last()
                .is_some_and(|m| m.month > ReplayMonth::from(earlier));
        (self.since? <= opened && !gone).then_some((earlier, start, until))
    }

    /// Counts back from the latest month, which must be this one or the last.
    fn top_artist_run(&self, today: time::Date) -> Option<(String, u32)> {
        let current = ReplayMonth::from(today);
        let newest = self.months.first()?.month;
        if newest != current && newest != current.before() {
            return None;
        }
        // By name, as the ranking groups an artist's channels.
        let mut scratch = String::new();
        let name = self
            .top_artist_in_months(std::iter::once(&self.months[0]), &mut scratch)?
            .name;
        let key = name.to_lowercase();
        let mut run = 1u32;
        for pair in self.months.windows(2) {
            let (newer, older) = (pair[0].month, pair[1].month);
            if older != newer.before()
                || !self
                    .top_artist_in_months(std::iter::once(&pair[1]), &mut scratch)
                    .is_some_and(|artist| eq_lowercased(artist.name, &key))
            {
                break;
            }
            run += 1;
        }
        (run > 1).then(|| (name.to_owned(), run))
    }

    /// Top-1 artist directly over `months` without building a full `Summary` or song map.
    fn top_artist_in_months<'a>(
        &'a self,
        months: impl Iterator<Item = &'a MonthPlays>,
        scratch: &mut String,
    ) -> Option<ArtistEntry<'a>> {
        let mut artists: HashMap<String, ArtistEntry<'a>> = HashMap::new();
        for month in months {
            for (id, &tally) in &month.songs {
                if let Some(track) = self.tracks.get(id) {
                    add_artists(&mut artists, track, tally, scratch);
                }
            }
        }
        artists
            .into_values()
            .filter(|entry| entry.id.is_some())
            .min_by(|a, b| {
                b.tally
                    .cmp(&a.tally)
                    .then_with(|| (a.name, a.id.unwrap_or("")).cmp(&(b.name, b.id.unwrap_or(""))))
            })
    }

    /// Day 1 at index 0 up to the last recorded day in `month`; empty if none recorded.
    pub fn minutes_by_day(&self, month: ReplayMonth) -> Vec<u64> {
        let Some(found) = self.months.iter().find(|m| m.month == month) else {
            return Vec::new();
        };
        let last = found
            .days
            .keys()
            .copied()
            .filter(|&d| (1..=31).contains(&d))
            .max()
            .unwrap_or(0);
        if last == 0 {
            return Vec::new();
        }
        (1..=last)
            .map(|day| minutes(found.days.get(&day).map_or(0, |t| t.ms)))
            .collect()
    }

    /// Top artist IDs across all time (for Release Radar's pool), most played first.
    pub fn top_artists(&self, limit: usize) -> Vec<String> {
        let mut artists: HashMap<String, ArtistEntry<'_>> = HashMap::new();
        let mut scratch = String::new();
        for month in &self.months {
            for (id, &tally) in &month.songs {
                let Some(track) = self.tracks.get(id) else {
                    continue;
                };
                // Skip videos and podcast episodes whose channel IDs aren't music artists.
                if track.video || track.is_episode() {
                    continue;
                }
                add_artists(&mut artists, track, tally, &mut scratch);
            }
        }
        let items: Vec<(&ArtistEntry<'_>, Tally)> = artists
            .values()
            .filter(|entry| entry.id.is_some())
            .map(|entry| (entry, entry.tally))
            .collect();
        ranked(items, limit, |a| (a.name, a.id.unwrap_or("")))
            .into_iter()
            .filter_map(|(a, _)| a.id.map(str::to_owned))
            .collect()
    }

    /// Milestones, streaks, top songs past the first step, and each year's top artist.
    pub fn milestones(&self, today: time::Date, top: usize) -> Milestones {
        let plays = self.plays_by_id();
        let mut total_ms: u64 = 0;
        let mut active_days: HashSet<i32> = HashSet::new();
        let mut years: Vec<i32> = Vec::new();
        for month in &self.months {
            total_ms = total_ms.saturating_add(month.total.ms);
            years.push(month.month.year);
            if let Ok(m) = time::Month::try_from(month.month.month) {
                for (&day, &tally) in &month.days {
                    if (tally.ms > 0 || tally.plays > 0)
                        && let Ok(date) = time::Date::from_calendar_date(month.month.year, m, day)
                    {
                        active_days.insert(date.to_julian_day());
                    }
                }
            }
        }

        let today_jd = today.to_julian_day();
        let mut back = if active_days.contains(&today_jd) {
            today_jd
        } else {
            today_jd - 1
        };
        let mut streak = 0u32;
        while active_days.contains(&back) {
            streak += 1;
            back -= 1;
        }
        let longest_streak = active_days
            .iter()
            .copied()
            .filter(|d| !active_days.contains(&(d - 1)))
            .map(|start| {
                let mut len = 0u32;
                let mut cur = start;
                while active_days.contains(&cur) {
                    len += 1;
                    cur += 1;
                }
                len
            })
            .max()
            .unwrap_or(0);

        let first_step = PLAY_STEPS[0];
        let mut milestone_songs: Vec<(&Track, u32)> = plays
            .into_iter()
            .filter(|&(_, count)| count >= first_step)
            .filter_map(|(id, count)| self.tracks.get(id).map(|t| (t, count)))
            .collect();
        let cmp_songs = |(a, pa): &(&Track, u32), (b, pb): &(&Track, u32)| {
            pb.cmp(pa).then_with(|| a.title.cmp(&b.title))
        };
        if top == 0 {
            milestone_songs.clear();
        } else {
            if milestone_songs.len() > top {
                milestone_songs.select_nth_unstable_by(top, cmp_songs);
                milestone_songs.truncate(top);
            }
            milestone_songs.sort_unstable_by(cmp_songs);
        }
        let songs = milestone_songs
            .into_iter()
            .filter_map(|(track, count)| {
                step_u32(count, &PLAY_STEPS).map(|plays| MilestoneSong {
                    track: track.clone(),
                    plays,
                })
            })
            .collect();

        years.sort_unstable_by(|a, b| b.cmp(a));
        years.dedup();
        let mut scratch = String::new();
        let top_artists = years
            .into_iter()
            .filter_map(|year| {
                let entry = self.top_artist_in_months(
                    self.months.iter().filter(|m| m.month.year == year),
                    &mut scratch,
                )?;
                let id = entry.id?;
                Some(MilestoneYear {
                    year,
                    artist: Card {
                        subtitle: api::plays(entry.tally.plays.into()),
                        thumb: self.artist_thumbnails.get(id).cloned(),
                        ..Card::bare(CardKind::Artist, id, entry.name)
                    },
                })
            })
            .collect();

        Milestones {
            hours: step_u64(total_ms / 3_600_000, &HOUR_STEPS),
            streak,
            longest_streak,
            songs,
            artist_run: self.top_artist_run(today),
            top_artists,
        }
    }

    /// Unix `(from, to)` window worth asking Last.fm for, bounded by `MONTHS_KEPT` and `since`.
    pub fn scrobble_window(&self, now: time::OffsetDateTime) -> Option<(i64, i64)> {
        let oldest = oldest_kept_date(now.date())
            .midnight()
            .assume_offset(now.offset())
            .unix_timestamp();
        let from = self
            .imports
            .iter()
            .filter(|span| span.source == HistorySource::LastFm)
            .map(|span| span.to)
            .fold(oldest, i64::max);
        let to = self.since.unwrap_or_else(|| now.unix_timestamp());
        (to > from).then_some((from, to))
    }

    /// Filters `plays` against existing spans and month cap into contiguous per-month batches.
    fn batches(
        &self,
        plays: &[HistoryPlay],
        source: HistorySource,
        offset_at: OffsetAt,
        offsets: &mut OffsetCache,
    ) -> Vec<ImportBatch> {
        // Spotify and other apps scrobble to Last.fm, so Last.fm overlaps every other source.
        let mut raw_spans: Vec<(i64, i64)> = self
            .imports
            .iter()
            .filter(|s| {
                s.source == source
                    || s.source == HistorySource::LastFm
                    || source == HistorySource::LastFm
            })
            .map(|s| {
                (
                    s.from.saturating_sub(SPAN_SLACK),
                    s.to.saturating_add(SPAN_SLACK),
                )
            })
            .collect();
        raw_spans.sort_unstable_by_key(|&(from, _)| from);
        let mut spans: Vec<(i64, i64)> = Vec::with_capacity(raw_spans.len());
        for (from, to) in raw_spans {
            if let Some(last) = spans.last_mut()
                && from <= last.1
            {
                if to > last.1 {
                    last.1 = to;
                }
            } else {
                spans.push((from, to));
            }
        }

        let mut span_idx = 0usize;
        let mut covered = |at: i64| -> bool {
            if spans.is_empty() {
                return false;
            }
            if span_idx < spans.len() && at >= spans[span_idx].0 {
                while span_idx < spans.len() && spans[span_idx].1 < at {
                    span_idx += 1;
                }
                return span_idx < spans.len() && spans[span_idx].0 <= at;
            }
            let pos = spans[..span_idx].partition_point(|&(from, _)| from <= at);
            if pos > 0 {
                span_idx = pos - 1;
                at <= spans[pos - 1].1
            } else {
                span_idx = 0;
                false
            }
        };

        let cutoff = source.holds_lily_plays().then_some(self.since).flatten();
        // A play from the future is a bad row; a day's slack covers time zones.
        let latest = time::OffsetDateTime::now_utc().unix_timestamp() + SPAN_GAP;

        let mut fresh: Vec<ImportBatch> = Vec::new();
        let mut keys: HashSet<ReplayMonth> = self.months.iter().map(|m| m.month).collect();
        for (index, play) in plays.iter().enumerate() {
            if play.at > latest || cutoff.is_some_and(|c| play.at >= c) || covered(play.at) {
                continue;
            }
            let Some(dt) = offsets.local_time(play.at, offset_at) else {
                continue;
            };
            let month = month_of(dt);
            if let Some(last) = fresh.last_mut()
                && last.month == month
                && last.range.end == index
            {
                last.range.end = index + 1;
            } else {
                keys.insert(month);
                fresh.push(ImportBatch {
                    month,
                    range: index..index + 1,
                });
            }
        }

        // Keep only the newest `MONTHS_KEPT` months across existing and incoming plays.
        if keys.len() > MONTHS_KEPT {
            let mut all_months: Vec<ReplayMonth> = keys.into_iter().collect();
            all_months.sort_unstable_by(|a, b| b.cmp(a));
            let kept: HashSet<ReplayMonth> = all_months.into_iter().take(MONTHS_KEPT).collect();
            fresh.retain(|batch| kept.contains(&batch.month));
        }
        fresh
    }

    /// Filters and ranks `history` to plays Replay would keep, putting searchable top songs first.
    pub fn importable(&self, history: &ListeningHistory, offset_at: OffsetAt) -> ListeningHistory {
        let Some(source) = history.source() else {
            return history.clone();
        };
        let mut offsets = OffsetCache::default();
        let taken = self.batches(history.plays(), source, offset_at, &mut offsets);
        if taken.is_empty() {
            return ListeningHistory::ranked(source, Vec::new(), Vec::new(), 0);
        }

        let mut counts: HashMap<ReplayMonth, HashMap<usize, u32>> = HashMap::new();
        let mut total_plays = 0usize;
        for batch in &taken {
            total_plays += batch.range.len();
            let songs = counts.entry(batch.month).or_default();
            for play in &history.plays()[batch.range.clone()] {
                *songs.entry(play.song).or_insert(0) += 1;
            }
        }

        // Dense vectors indexed by song avoid per-song hashing during ranking.
        let mut totals: Vec<(u32, bool)> = vec![(0, false); history.songs().len()];
        for songs in counts.values() {
            let all_fit = songs.len() <= SONGS_PER_MONTH;
            for (&song, &plays) in songs {
                totals[song].0 = totals[song].0.saturating_add(plays);
                if all_fit {
                    totals[song].1 = true;
                }
            }
            if !all_fit {
                let mut ranked_month: Vec<(usize, u32)> =
                    songs.iter().map(|(&s, &p)| (s, p)).collect();
                ranked_month.select_nth_unstable_by(SONGS_PER_MONTH, |(sa, pa), (sb, pb)| {
                    pb.cmp(pa).then_with(|| sa.cmp(sb))
                });
                for &(song, _) in &ranked_month[..SONGS_PER_MONTH] {
                    totals[song].1 = true;
                }
            }
        }

        let mut ranked_songs: Vec<usize> = totals
            .iter()
            .enumerate()
            .filter_map(|(idx, &(plays, _))| (plays > 0).then_some(idx))
            .collect();
        ranked_songs.sort_unstable_by(|&a, &b| {
            let (pa, ta) = totals[a];
            let (pb, tb) = totals[b];
            tb.cmp(&ta)
                .then_with(|| pb.cmp(&pa))
                .then_with(|| a.cmp(&b))
        });

        let mut places: Vec<usize> = vec![0; history.songs().len()];
        for (new_i, &old_i) in ranked_songs.iter().enumerate() {
            places[old_i] = new_i;
        }
        let top_count = ranked_songs
            .iter()
            .take_while(|&&old_i| totals[old_i].1)
            .count();

        let songs = ranked_songs
            .into_iter()
            .map(|old_i| history.songs()[old_i].clone())
            .collect();
        let mut plays = Vec::with_capacity(total_plays);
        for batch in &taken {
            for play in &history.plays()[batch.range.clone()] {
                plays.push(HistoryPlay {
                    song: places[play.song],
                    at: play.at,
                    seconds: play.seconds,
                });
            }
        }
        ListeningHistory::ranked(source, songs, plays, top_count.min(MAX_ROWS))
    }

    /// Merges `history` using matched YouTube tracks in `found`; unmatched plays still count in totals.
    pub fn merge_imported(
        &mut self,
        history: &ListeningHistory,
        found: &HashMap<SongKey, Track>,
        offset_at: OffsetAt,
    ) -> bool {
        let Some(source) = history.source() else {
            return false;
        };
        let mut offsets = OffsetCache::default();
        let taken = self.batches(history.plays(), source, offset_at, &mut offsets);
        if taken.is_empty() {
            return false;
        }

        let total_plays: usize = taken.iter().map(|b| b.range.len()).sum();
        let mut times = Vec::with_capacity(total_plays);
        for batch in &taken {
            for play in &history.plays()[batch.range.clone()] {
                times.push(play.at);
            }
        }
        times.sort_unstable();
        let Some(&first_time) = times.first() else {
            return false;
        };

        #[derive(Default)]
        struct BorrowedDayBucket<'a> {
            total: Tally,
            songs: HashMap<&'a str, Tally>,
        }

        impl<'a> BorrowedDayBucket<'a> {
            fn add(&mut self, tally: Tally, id: Option<&'a str>) {
                self.total.add(tally);
                if let Some(id) = id {
                    self.songs.entry(id).or_default().add(tally);
                }
            }
        }

        #[derive(Default)]
        struct HeardMonth<'a> {
            songs: HashMap<&'a str, (&'a Track, Tally)>,
            unmatched: Tally,
            days: HashMap<u8, Tally>,
            hours: [Tally; 24],
            detail: HashMap<u8, BorrowedDayBucket<'a>>,
        }

        // Takeout and Last.fm omit duration, so unmatched plays borrow the matched ones' average.
        let (sum_dur, count_dur) = found
            .values()
            .filter_map(|t| t.duration)
            .fold((0u64, 0u64), |(s, c), d| (s + u64::from(d), c + 1));
        let average_secs = sum_dur.checked_div(count_dur).unwrap_or(0);
        // Days older than the newest play's window would only be dropped.
        let recent_jd = times
            .last()
            .and_then(|&last| offsets.local_time(last, offset_at))
            .map(|dt| dt.date().to_julian_day() - DAYS_KEPT as i32);

        // Pre-resolve unique history rows once instead of recomputing `SongKey` per play.
        let matched: Vec<Option<&Track>> = history
            .songs()
            .iter()
            .map(|row| found.get(&SongKey::from_row(row)))
            .collect();

        let mut heard: HashMap<ReplayMonth, HeardMonth<'_>> = HashMap::new();
        for batch in &taken {
            let bucket = heard.entry(batch.month).or_default();
            for play in &history.plays()[batch.range.clone()] {
                let Some(dt) = offsets.local_time(play.at, offset_at) else {
                    continue;
                };
                let track = matched[play.song];
                let ms = play
                    .seconds
                    .map(|s| (s * 1000.0).round() as u64)
                    .or_else(|| track.and_then(|t| t.duration).map(|d| u64::from(d) * 1000))
                    .unwrap_or(average_secs * 1000);
                let tally = Tally { plays: 1, ms };
                if let Some(track) = track {
                    bucket
                        .songs
                        .entry(track.id.as_str())
                        .or_insert((track, Tally::default()))
                        .1
                        .add(tally);
                } else {
                    bucket.unmatched.add(tally);
                }
                bucket.days.entry(dt.day()).or_default().add(tally);
                bucket.hours[usize::from(dt.hour())].add(tally);
                if recent_jd.is_some_and(|cut| dt.date().to_julian_day() > cut) {
                    bucket
                        .detail
                        .entry(dt.day())
                        .or_default()
                        .add(tally, track.map(|t| t.id.as_str()));
                }
            }
        }

        // Newest month first so oldest go; combine previous plays before trimming per month/day.
        let mut by_month: Vec<(ReplayMonth, HeardMonth<'_>)> = heard.into_iter().collect();
        by_month.sort_unstable_by(|(a, _), (b, _)| b.cmp(a));
        let today = today_jd();
        for (month, bucket) in by_month {
            let Some(at) = self.month_index_deferred(month, true) else {
                continue;
            };
            {
                let entry = &mut self.months[at];
                entry.total.add(bucket.unmatched);
                for (&id, &(_, tally)) in &bucket.songs {
                    entry.total.add(tally);
                    match entry.songs.get_mut(id) {
                        Some(kept) => kept.add(tally),
                        None => {
                            entry.songs.insert(id.to_owned(), tally);
                        }
                    }
                }
                trim_songs(&mut entry.songs, SONGS_PER_MONTH);
                for (day, tally) in bucket.days {
                    entry.add_day_hour(Some(day), None, tally);
                }
                for (hour, tally) in bucket.hours.into_iter().enumerate() {
                    entry.add_day_hour(None, Some(hour as u8), tally);
                }
                for (&id, &(track, _)) in &bucket.songs {
                    if entry.songs.contains_key(id) {
                        keep_track(&mut self.tracks, id, track);
                    }
                }
            }
            if !bucket.detail.is_empty()
                && let Ok(m) = time::Month::try_from(month.month)
                && let Ok(first) = time::Date::from_calendar_date(month.year, m, 1)
            {
                let first_jd = first.to_julian_day();
                let mut details: Vec<(u8, BorrowedDayBucket<'_>)> =
                    bucket.detail.into_iter().collect();
                details.sort_unstable_by(|(a, _), (b, _)| b.cmp(a));
                let latest = today + 1;
                for (day_num, detail) in details {
                    let day = first_jd + i32::from(day_num) - 1;
                    if detail.total == Tally::default() || day > latest {
                        continue;
                    }
                    let newest = (self.daily.iter().map(|d| d.day))
                        .find(|&d| d <= latest)
                        .map_or(day, |d| d.max(day));
                    let oldest = newest - DAYS_KEPT as i32;
                    if day <= oldest {
                        continue;
                    }
                    let day_at =
                        if let Some(found_at) = self.daily.iter().position(|d| d.day == day) {
                            found_at
                        } else {
                            let pos = self
                                .daily
                                .iter()
                                .position(|d| d.day < day)
                                .unwrap_or(self.daily.len());
                            self.daily.insert(
                                pos,
                                DayPlays {
                                    day,
                                    songs: HashMap::new(),
                                    total: Tally::default(),
                                },
                            );
                            pos
                        };
                    {
                        let kept = &mut self.daily[day_at];
                        kept.total.add(detail.total);
                        for (&id, &tally) in &detail.songs {
                            if tally == Tally::default() {
                                continue;
                            }
                            let has_track =
                                bucket.songs.contains_key(id) || self.tracks.contains_key(id);
                            if let Some(sum) = kept.songs.get_mut(id) {
                                sum.add(tally);
                            } else if tally.plays > 0 && has_track {
                                kept.songs.insert(id.to_owned(), tally);
                            }
                        }
                        trim_songs(&mut kept.songs, SONGS_PER_DAY);
                        for &id in detail.songs.keys() {
                            if kept.songs.contains_key(id)
                                && let Some(&(track, _)) = bucket.songs.get(id)
                            {
                                keep_track(&mut self.tracks, id, track);
                            }
                        }
                    }
                    while self.daily.last().is_some_and(|d| d.day <= oldest) {
                        self.daily.pop();
                    }
                }
            }
        }
        self.sweep_unheld_tracks();

        let mut from = first_time;
        let mut to = first_time;
        for &at in &times[1..] {
            if at - to > SPAN_GAP {
                self.imports.push(ImportSpan { source, from, to });
                from = at;
            }
            to = at;
        }
        self.imports.push(ImportSpan { source, from, to });

        // Once full, spans before the oldest kept month can't block any importable play.
        if self.months.len() == MONTHS_KEPT
            && let Some(oldest) = self.months.last()
            && let Some(utc) = month_start_ts(oldest.month, time::UtcOffset::UTC)
            && let Some(at) = offsets.local_time(utc, offset_at)
            && let Some(start) = month_start_ts(oldest.month, at.offset())
        {
            self.imports.retain(|span| span.to + SPAN_SLACK >= start);
        }
        self.bulk_revision = self.bulk_revision.wrapping_add(1);
        self.live_revision = self.live_revision.wrapping_add(1);
        true
    }

    fn plays_by_id(&self) -> HashMap<&str, u32> {
        let mut plays = HashMap::new();
        for month in &self.months {
            for (id, tally) in &month.songs {
                let total = plays.entry(id.as_str()).or_insert(0u32);
                *total = total.saturating_add(tally.plays);
            }
        }
        plays
    }
}

/// Keeps the `limit` most-played songs in O(N) via selection instead of repeated linear scans.
fn trim_songs(songs: &mut HashMap<String, Tally>, limit: usize) {
    if songs.len() <= limit {
        return;
    }
    let mut ranked: Vec<(String, Tally)> = songs.drain().collect();
    ranked.select_nth_unstable_by(limit, |(ia, ta), (ib, tb)| {
        tb.cmp(ta).then_with(|| ia.cmp(ib))
    });
    ranked.truncate(limit);
    songs.extend(ranked);
}

/// The song to drop for `new`, sparing it, or a full list would take none.
fn least_played(songs: &HashMap<String, Tally>, new: &str) -> Option<String> {
    (songs.iter())
        .filter(|(kept, _)| kept.as_str() != new)
        .min_by_key(|(kept, tally)| (**tally, Reverse(*kept)))
        .map(|(kept, _)| kept.clone())
}

fn keep_track(tracks: &mut HashMap<String, Track>, id: &str, track: &Track) {
    match tracks.get_mut(id) {
        Some(kept) => update(kept, track),
        None => {
            tracks.insert(id.to_owned(), track.clone());
        }
    }
}

/// The song as last played, keeping what an earlier play knew and this one
/// lacks, as rows from some places carry no album, artist IDs or artwork.
fn update(kept: &mut Track, played: &Track) {
    let earlier = std::mem::replace(kept, played.clone());
    let ided = |track: &Track| track.artists.iter().any(|a| a.id.is_some());
    if !ided(kept) && ided(&earlier) {
        kept.artists = earlier.artists;
    }
    if kept.album.is_none() {
        kept.album = earlier.album;
    }
    if kept.thumb.is_none() {
        kept.thumb = earlier.thumb;
    }
}

// checks whether name lowercases to lower_key without per-track heap allocations
fn eq_lowercased(name: &str, lower_key: &str) -> bool {
    if name == lower_key {
        return true;
    }
    if name.is_ascii() {
        return lower_key.is_ascii() && name.eq_ignore_ascii_case(lower_key);
    }
    if !name.contains('Σ') {
        return name
            .chars()
            .flat_map(char::to_lowercase)
            .eq(lower_key.chars());
    }
    name.to_lowercase() == lower_key
}

/// Lowercases `name` into a reusable buffer without allocating on ASCII or non-sigma Unicode.
fn lowercase_into(name: &str, scratch: &mut String) {
    scratch.clear();
    if name.is_ascii() {
        scratch.reserve(name.len());
        for b in name.bytes() {
            scratch.push(b.to_ascii_lowercase() as char);
        }
    } else if !name.contains('Σ') {
        scratch.reserve(name.len());
        for c in name.chars() {
            for lc in c.to_lowercase() {
                scratch.push(lc);
            }
        }
    } else {
        scratch.push_str(&name.to_lowercase());
    }
}

struct ImportBatch {
    month: ReplayMonth,
    range: Range<usize>,
}

enum SongTallies<'a> {
    Single(&'a HashMap<String, Tally>),
    Merged(HashMap<&'a str, Tally>),
}

impl<'a> SongTallies<'a> {
    fn len(&self) -> usize {
        match self {
            Self::Single(map) => map.len(),
            Self::Merged(map) => map.len(),
        }
    }

    fn for_each(&self, mut visit: impl FnMut(&'a str, Tally)) {
        match self {
            Self::Single(map) => {
                for (id, &tally) in *map {
                    visit(id.as_str(), tally);
                }
            }
            Self::Merged(map) => {
                for (&id, &tally) in map {
                    visit(id, tally);
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
struct SongRank<'a> {
    tally: Tally,
    id: &'a str,
}

impl<'a> SongRank<'a> {
    fn beats(self, other: Self) -> bool {
        self.tally > other.tally || (self.tally == other.tally && self.id < other.id)
    }
}

struct ArtistEntry<'a> {
    name: &'a str,
    id: Option<&'a str>,
    tally: Tally,
    best_channel_song: Option<SongRank<'a>>,
}

fn eq_ignore_case(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    if a.is_ascii() && b.is_ascii() {
        return a.eq_ignore_ascii_case(b);
    }
    if !a.contains('Σ') && !b.contains('Σ') {
        return a
            .chars()
            .flat_map(char::to_lowercase)
            .eq(b.chars().flat_map(char::to_lowercase));
    }
    a.to_lowercase() == b.to_lowercase()
}

/// Visits `track`'s artists deduplicated case-insensitively without heap allocation for 1-2 artists.
fn unique_song_artists<'a>(track: &'a Track, mut visit: impl FnMut(&'a str, Option<&'a str>)) {
    match track.artists.as_slice() {
        [] => {}
        [only] => visit(&only.name, only.id.as_deref()),
        [first, second] => {
            if eq_ignore_case(&first.name, &second.name) {
                visit(&first.name, first.id.as_deref().or(second.id.as_deref()));
            } else {
                visit(&first.name, first.id.as_deref());
                visit(&second.name, second.id.as_deref());
            }
        }
        many => {
            let mut unique: Vec<(&'a str, Option<&'a str>)> = Vec::with_capacity(many.len());
            for artist in many {
                if let Some((_, id)) = unique
                    .iter_mut()
                    .find(|(name, _)| eq_ignore_case(name, &artist.name))
                {
                    if id.is_none() {
                        *id = artist.id.as_deref();
                    }
                } else {
                    unique.push((&artist.name, artist.id.as_deref()));
                }
            }
            for (name, id) in unique {
                visit(name, id);
            }
        }
    }
}

/// Folds `track`'s artists by lowercased name, picking the strongest song's channel ID deterministically.
fn add_artists<'a>(
    artists: &mut HashMap<String, ArtistEntry<'a>>,
    track: &'a Track,
    tally: Tally,
    scratch: &mut String,
) {
    let rank = SongRank {
        tally,
        id: track.id.as_str(),
    };
    unique_song_artists(track, |name, id| {
        lowercase_into(name, scratch);
        if let Some(entry) = artists.get_mut(scratch.as_str()) {
            entry.tally.add(tally);
            if id.is_some() && entry.best_channel_song.is_none_or(|best| rank.beats(best)) {
                entry.name = name;
                entry.id = id;
                entry.best_channel_song = Some(rank);
            }
        } else {
            artists.insert(
                scratch.clone(),
                ArtistEntry {
                    name,
                    id,
                    tally,
                    best_channel_song: id.map(|_| rank),
                },
            );
        }
    });
}

/// The `top` most played, ties by the longer heard, then by name and ID, so
/// the order holds between opens.
fn ranked<'a, T: ?Sized>(
    mut items: Vec<(&'a T, Tally)>,
    top: usize,
    name: impl Fn(&'a T) -> (&'a str, &'a str),
) -> Vec<(&'a T, Tally)> {
    if top == 0 || items.is_empty() {
        items.clear();
        return items;
    }
    let cmp = |(a, x): &(&'a T, Tally), (b, y): &(&'a T, Tally)| {
        y.cmp(x).then_with(|| name(*a).cmp(&name(*b)))
    };
    if top == 1 {
        return items.into_iter().min_by(cmp).into_iter().collect();
    }
    if items.len() > top {
        items.select_nth_unstable_by(top, &cmp);
        items.truncate(top);
    }
    items.sort_unstable_by(cmp);
    items
}

fn load(path: &Path) -> io::Result<Replay> {
    let mut held = lock(&FILE);
    let stamp = replay_stamp(path);
    let cached = match held.as_ref() {
        Some((cached_path, cached_stamp, cached))
            if cached_path == path && *cached_stamp == stamp =>
        {
            Some(cached.clone())
        }
        _ => None,
    };
    let mut replay = match cached {
        Some(replay) => replay,
        None => {
            held.take();
            let fresh = read(path)?;
            let fresh_stamp = replay_stamp(path);
            held.insert((path.to_path_buf(), fresh_stamp, fresh))
                .2
                .clone()
        }
    };
    replay.merge(&lock(&UNSAVED));
    Ok(replay)
}

fn artist_stats(path: &Path, id: &str, name: &str, top: usize) -> io::Result<Option<ReplayArtist>> {
    let mut held = lock(&FILE);
    let stamp = replay_stamp(path);
    // Taken first so the old copy goes before a new one is read.
    let (_, _, file) = match held.take() {
        Some(kept) if kept.0 == path && kept.1 == stamp => held.insert(kept),
        _ => {
            let fresh = read(path)?;
            let fresh_stamp = replay_stamp(path);
            held.insert((path.to_path_buf(), fresh_stamp, fresh))
        }
    };
    // UNSAVED is held only to look and to merge, as the UI thread hands plays over through it.
    if lock(&UNSAVED).is_empty() {
        return Ok(file.artist(id, name, top));
    }
    let mut replay = file.clone();
    replay.merge(&lock(&UNSAVED));
    Ok(replay.artist(id, name, top))
}

fn load_strict(path: &Path) -> io::Result<Replay> {
    let _file = lock(&FILE);
    recover(path)?;
    let mut replay = match try_read_json_within(path, MOST_BYTES) {
        Ok(replay) => replay,
        Err(ReadJsonError::Io(e)) if e.kind() == io::ErrorKind::NotFound => Replay::default(),
        Err(ReadJsonError::Io(e)) => return Err(e),
        Err(ReadJsonError::TooLarge) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Replay's file is too large",
            ));
        }
        Err(ReadJsonError::Invalid) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Replay's file wouldn't read",
            ));
        }
    };
    replay_wal(path, &mut replay)?;
    replay.merge(&lock(&UNSAVED));
    Ok(replay)
}

fn restore(path: &Path, backup: &Replay) -> io::Result<()> {
    let mut held = lock(&FILE);
    let dropped = std::mem::take(&mut *lock(&UNSAVED));
    let written = match path.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(dir) => std::fs::create_dir_all(dir),
        None => Ok(()),
    }
    .and_then(|()| write(path, backup));
    if let Err(e) = written {
        lock(&UNSAVED).absorb(dropped);
        return Err(e);
    }
    held.take();
    Ok(())
}

// Stages the new file, deletes the WAL it folds in as the commit, then moves it into place.
fn write(path: &Path, replay: &Replay) -> io::Result<()> {
    let staged = staged_path(path);
    // Plain JSON, not gzip: older builds read this file and would set a gzipped one aside.
    try_write_json(&staged, replay, false)?;
    let committed = match std::fs::remove_file(wal_path(path)) {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => {
            let _ = std::fs::remove_file(&staged);
            return Err(e);
        }
    };
    if let Err(e) = std::fs::rename(&staged, path) {
        // With no WAL gone, dropping the copy undoes the write; otherwise `recover` moves it in.
        if !committed && std::fs::remove_file(&staged).is_ok() {
            return Err(e);
        }
        log::warn!("could not move Replay's file into place: {e}");
    }
    Ok(())
}

fn append_wal(wal: &Path, plays: &Plays) -> io::Result<u64> {
    // Leading newline isolates this entry from any crash-truncated previous line.
    let mut line = Vec::with_capacity(256);
    line.push(b'\n');
    serde_json::to_writer(&mut line, plays).map_err(io::Error::other)?;
    line.push(b'\n');
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(wal)?;
    io::Write::write_all(&mut file, &line)?;
    Ok(file.metadata().map_or(line.len() as u64, |m| m.len()))
}

fn replay_wal(path: &Path, replay: &mut Replay) -> io::Result<()> {
    let wal = wal_path(path);
    let file = match std::fs::File::open(&wal) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let mut bytes = Vec::new();
    io::Read::read_to_end(&mut io::Read::take(file, MOST_BYTES), &mut bytes)?;
    for line in bytes.split(|&b| b == b'\n') {
        if line.is_empty() {
            continue;
        }
        // Ignore a truncated or corrupt trailing WAL line cleanly.
        if let Ok(plays) = serde_json::from_slice::<Plays>(line) {
            replay.merge(&plays);
        }
    }
    Ok(())
}

fn save(path: &Path) -> io::Result<()> {
    store(path, false)
}

/// Saves, then with `fold` also folds the WAL into `replay.json` whatever its size.
fn store(path: &Path, fold: bool) -> io::Result<()> {
    let mut held = lock(&FILE);
    // Before any append, as a new WAL would make a committed staged copy look cut short.
    recover(path)?;
    let plays = std::mem::take(&mut *lock(&UNSAVED));
    let wal = wal_path(path);
    if plays.is_empty() && (!fold || file_stamp(&wal).is_none()) {
        return Ok(());
    }
    let current_json = file_stamp(path);
    let json_changed_externally = matches!(
        held.as_ref(),
        Some((cached_path, cached_stamp, _))
            if cached_path == path && cached_stamp.json != current_json
    );
    if json_changed_externally {
        held.take();
        let written = read(path).and_then(|mut replay| {
            replay.merge(&plays);
            write(path, &replay)?;
            *held = Some((path.to_path_buf(), replay_stamp(path), replay));
            Ok(())
        });
        if written.is_err() {
            lock(&UNSAVED).absorb(plays);
        }
        return written;
    }

    let pre_wal = file_stamp(&wal);
    // Appended even when folding, so a fold that fails at exit leaves the plays in the WAL.
    let wal_size = if plays.is_empty() {
        0
    } else {
        match append_wal(&wal, &plays) {
            Ok(size) => size,
            Err(e) => {
                lock(&UNSAVED).absorb(plays);
                return Err(e);
            }
        }
    };

    if fold || wal_size > WAL_COMPACT_BYTES {
        let compacted = match held.take() {
            Some((cached_path, cached_stamp, mut cached))
                if cached_path == path
                    && cached_stamp.json == current_json
                    && cached_stamp.wal == pre_wal =>
            {
                cached.merge(&plays);
                Ok(cached)
            }
            _ => read(path),
        };
        // The plays are in the WAL either way, so a failed fold only waits for the next.
        match compacted.and_then(|replay| write(path, &replay).map(|()| replay)) {
            Ok(replay) => *held = Some((path.to_path_buf(), replay_stamp(path), replay)),
            Err(e) => log::warn!("could not fold Replay's log into its file: {e}"),
        }
        return Ok(());
    }

    let mut invalidate = false;
    if let Some((cached_path, cached_stamp, cached)) = held.as_mut()
        && cached_path == path
    {
        if cached_stamp.json == current_json && cached_stamp.wal == pre_wal {
            cached.merge(&plays);
            cached_stamp.wal = file_stamp(&wal);
        } else {
            invalidate = true;
        }
    }
    if invalidate {
        held.take();
    }
    Ok(())
}

fn save_import(
    path: &Path,
    history: &ListeningHistory,
    found: &HashMap<SongKey, Track>,
    offset_at: OffsetAt,
) -> io::Result<bool> {
    rewrite(path, |replay| {
        replay.merge_imported(history, found, offset_at)
    })
}

fn save_artist_thumbnails(path: &Path, entries: &HashMap<String, String>) -> io::Result<bool> {
    if entries.is_empty() {
        return Ok(false);
    }
    rewrite(path, |replay| replay.store_artist_thumbnails(entries))
}

/// Applies `change` to the file with the plays handed over merged in, writing only if
/// either changed it; returns what `change` did. Reuses the held copy while the files match.
fn rewrite(path: &Path, change: impl FnOnce(&mut Replay) -> bool) -> io::Result<bool> {
    let mut held = lock(&FILE);
    recover(path)?;
    let stamp = replay_stamp(path);
    let plays = std::mem::take(&mut *lock(&UNSAVED));
    let replay = match held.take() {
        Some((held_path, held_stamp, replay)) if held_path == path && held_stamp == stamp => {
            Ok(replay)
        }
        // Dropped first so a stale copy goes before a new one is read.
        stale => {
            drop(stale);
            read(path)
        }
    };
    let mut replay = match replay {
        Ok(replay) => replay,
        Err(e) => {
            lock(&UNSAVED).absorb(plays);
            return Err(e);
        }
    };
    replay.merge(&plays);
    let changed = change(&mut replay);
    if !changed && plays.is_empty() {
        *held = Some((path.to_path_buf(), stamp, replay));
        return Ok(false);
    }
    // A failed write drops the copy, as the plays merged into it go back to UNSAVED.
    match write(path, &replay) {
        Ok(()) => {
            *held = Some((path.to_path_buf(), replay_stamp(path), replay));
            Ok(changed)
        }
        Err(e) => {
            lock(&UNSAVED).absorb(plays);
            Err(e)
        }
    }
}

fn clear(path: &Path) -> io::Result<()> {
    let mut held = lock(&FILE);
    *lock(&UNSAVED) = Plays::default();
    held.take();
    // An empty Replay goes through the staged write, so a clear cut short finishes on the next load.
    write(path, &Replay::default())?;
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn read(path: &Path) -> io::Result<Replay> {
    recover(path)?;
    let mut replay: Replay =
        read_or_set_aside(path, MOST_BYTES, "Replay's file")?.unwrap_or_default();
    replay_wal(path, &mut replay)?;
    Ok(replay)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::ArtistRef;

    const NOVEMBER: ReplayMonth = ReplayMonth {
        year: 2026,
        month: 11,
    };

    const UTC: OffsetAt = |_| time::UtcOffset::UTC;
    /// A `now` long past, for tests of the hours alone.
    const EPOCH: time::OffsetDateTime = time::OffsetDateTime::UNIX_EPOCH;

    fn month(year: i32, month: u8) -> ReplayMonth {
        ReplayMonth { year, month }
    }

    fn moment(year: i32, month: u8, day: u8, hour: u8) -> time::OffsetDateTime {
        time::Date::from_calendar_date(year, time::Month::try_from(month).unwrap(), day)
            .unwrap()
            .with_hms(hour, 0, 0)
            .unwrap()
            .assume_utc()
    }

    fn date(year: i32, month: u8, day: u8) -> time::Date {
        time::Date::from_calendar_date(year, time::Month::try_from(month).unwrap(), day).unwrap()
    }

    fn song(id: &str, artists: &[(Option<&str>, &str)], album: Option<&str>) -> Track {
        Track {
            id: id.into(),
            title: format!("Song {id}"),
            artists: (artists.iter())
                .map(|&(id, name)| ArtistRef {
                    id: id.map(Into::into),
                    name: name.into(),
                })
                .collect(),
            album: album.map(|a| (a.into(), format!("Album {a}"))),
            thumb: Some(format!("https://i.ytimg.com/{id}.jpg")),
            ..Default::default()
        }
    }

    fn play(replay: &mut Replay, track: &Track, times: u32, secs: u64, at: ReplayMonth) {
        for _ in 0..times {
            let tally = Tally {
                plays: 1,
                ms: secs * 1000,
            };
            replay.add(&track.id, Some(track), at, tally, None, None);
        }
    }

    fn time_only(replay: &mut Replay, id: &str, secs: u64, at: ReplayMonth) {
        let tally = Tally {
            plays: 0,
            ms: secs * 1000,
        };
        replay.add(id, None, at, tally, None, None);
    }

    fn ids(tracks: &[Track]) -> Vec<&str> {
        tracks.iter().map(|t| t.id.as_str()).collect()
    }

    fn spotify_entry(title: &str, ms: u64, ending: &str) -> String {
        format!(
            r#"{{"ts": "{ending}", "ms_played": {ms}, "master_metadata_track_name": "{title}", "master_metadata_album_artist_name": "Band", "master_metadata_album_album_name": "Record"}}"#
        )
    }

    fn history_from(entries: &[String]) -> ListeningHistory {
        let mut h = ListeningHistory::new();
        assert!(h.read(format!("[{}]", entries.join(",")).as_bytes()));
        h
    }

    #[test]
    fn ranks_by_plays_then_time() {
        let mut replay = Replay::default();
        play(&mut replay, &song("a", &[], None), 3, 60, NOVEMBER);
        play(&mut replay, &song("b", &[], None), 3, 100, NOVEMBER);
        play(&mut replay, &song("c", &[], None), 1, 600, NOVEMBER);
        play(&mut replay, &song("d", &[], None), 3, 100, NOVEMBER);
        let summary = replay.summary(ReplayPeriod::AllTime, 3);
        assert_eq!(ids(&summary.songs), ["b", "d", "a"], "by time, then name");
        assert_eq!(summary.plays, 10);
        assert_eq!(summary.minutes, (180 + 300 + 600 + 300) / 60);
    }

    #[test]
    fn time_alone_joins_a_play_already_counted() {
        let mut replay = Replay::default();
        time_only(&mut replay, "a", 30, NOVEMBER);
        assert!(replay.is_empty());
        play(&mut replay, &song("a", &[], None), 1, 20, NOVEMBER);
        let mins = |r: &Replay| r.summary(ReplayPeriod::AllTime, 5).minutes;
        assert_eq!(mins(&replay), 1, "never none once anything was heard");
        time_only(&mut replay, "a", 70, NOVEMBER);
        assert_eq!(mins(&replay), 2, "90 s to the nearest minute");
        assert_eq!(replay.summary(ReplayPeriod::AllTime, 5).plays, 1);
    }

    #[test]
    fn periods_go_by_the_calendar_month_and_year() {
        let mut replay = Replay::default();
        play(&mut replay, &song("a", &[], None), 1, 0, NOVEMBER);
        play(&mut replay, &song("b", &[], None), 1, 0, month(2026, 10));
        play(&mut replay, &song("c", &[], None), 1, 0, month(2025, 12));
        let top = |period| replay.summary(period, 5).songs;
        assert_eq!(ids(&top(ReplayPeriod::Month(NOVEMBER))), ["a"]);
        assert_eq!(ids(&top(ReplayPeriod::Year(2026))), ["a", "b"]);
        assert_eq!(replay.summary(ReplayPeriod::AllTime, 5).plays, 3);
        assert_eq!(
            replay.periods(NOVEMBER),
            [
                ReplayPeriod::Month(NOVEMBER),
                ReplayPeriod::Year(2026),
                ReplayPeriod::AllTime,
                ReplayPeriod::Month(month(2026, 10)),
                ReplayPeriod::Month(month(2025, 12)),
                ReplayPeriod::Year(2025),
            ]
        );
        assert_eq!(
            replay.periods(month(2027, 1))[..4],
            [
                ReplayPeriod::Month(month(2027, 1)),
                ReplayPeriod::Year(2027),
                ReplayPeriod::AllTime,
                ReplayPeriod::Month(NOVEMBER),
            ],
            "an empty month still leads"
        );
    }

    #[test]
    fn minutes_by_month_keep_to_the_year_and_dropped_songs_time() {
        let mut replay = Replay::default();
        play(&mut replay, &song("a", &[], None), 1, 600, month(2026, 3));
        play(&mut replay, &song("b", &[], None), 2, 50, NOVEMBER);
        play(&mut replay, &song("c", &[], None), 1, 6000, month(2025, 3));
        time_only(&mut replay, "d", 60, month(2026, 3));
        let mut expected = [0; 12];
        expected[2] = 11;
        expected[10] = 2;
        assert_eq!(replay.minutes_by_month(2026), expected);
        assert_eq!(replay.minutes_by_month(2024), [0; 12]);
        let march = replay.summary(ReplayPeriod::Month(month(2026, 3)), 5);
        assert_eq!(ids(&march.songs), ["a"], "d isn't held");

        let json = r#"{"months":[{"month":{"year":2026,"month":13},"songs":{},"total":{"plays":1,"ms":600000}}]}"#;
        let thirteenth: Replay = serde_json::from_str(json).unwrap();
        assert_eq!(thirteenth.minutes_by_month(2026), [0; 12]);
    }

    #[test]
    fn artists_and_albums_come_from_the_songs() {
        let mut replay = Replay::default();
        let a = song("a", &[(Some("UCx"), "X")], Some("A"));
        let b = song("b", &[(None, "x")], Some("A"));
        let c = song("c", &[(Some("UCy"), "Y")], None);
        let d = song("d", &[(None, "Nobody")], None);
        for (track, times) in [(&a, 2), (&b, 1), (&c, 2), (&d, 5)] {
            play(&mut replay, track, times, 0, NOVEMBER);
        }
        let summary = replay.summary(ReplayPeriod::AllTime, 5);
        assert_eq!(summary.songs[0].id, "d", "played the most");
        let card_ids = |cards: &[Card]| cards.iter().map(|c| c.id.clone()).collect::<Vec<_>>();
        assert_eq!(card_ids(&summary.artists), ["UCx", "UCy"]);
        assert_eq!(summary.artists[0].subtitle, "3 plays");
        assert_eq!(card_ids(&summary.albums), ["A"]);
        assert_eq!(summary.albums[0].title, "Album A");
        assert!(summary.albums[0].thumb.is_some());
        assert_eq!(replay.top_artists(5), ["UCx", "UCy"]);
    }

    #[test]
    fn keeps_three_years_and_each_months_most_played() {
        let mut replay = Replay::default();
        for n in 0..=MONTHS_KEPT {
            let at = month(2020 + n as i32 / 12, (n % 12) as u8 + 1);
            play(&mut replay, &song(&format!("m{n}"), &[], None), 1, 0, at);
        }
        assert_eq!(replay.months.len(), MONTHS_KEPT);
        assert!(!replay.tracks.contains_key("m0"), "the oldest month's go");
        assert!(replay.tracks.contains_key(&format!("m{MONTHS_KEPT}")));

        let mut full = Replay::default();
        for n in 0..SONGS_PER_MONTH as u64 {
            let track = song(&format!("s{n}"), &[], None);
            play(&mut full, &track, 2, n + 1, NOVEMBER);
        }
        play(&mut full, &song("new", &[], None), 1, 0, NOVEMBER);
        let songs = &full.months[0].songs;
        assert_eq!(songs.len(), SONGS_PER_MONTH);
        assert!(songs.contains_key("new"), "the song just played is spared");
        assert!(!songs.contains_key("s0") && !full.tracks.contains_key("s0"));
        let summary = full.summary(ReplayPeriod::AllTime, 5);
        assert_eq!(summary.plays, 2 * SONGS_PER_MONTH as u64 + 1);
        time_only(&mut full, "s0", 60, NOVEMBER);
        assert_eq!(
            full.summary(ReplayPeriod::AllTime, 5).minutes,
            summary.minutes + 1
        );
    }

    #[test]
    fn a_later_play_keeps_what_an_earlier_one_knew() {
        let mut replay = Replay::default();
        let full = song("a", &[(Some("UCa"), "A")], Some("MPa"));
        play(&mut replay, &full, 1, 60, NOVEMBER);
        let bare = Track {
            title: "Renamed".into(),
            thumb: None,
            ..song("a", &[(None, "A")], None)
        };
        play(&mut replay, &bare, 1, 60, NOVEMBER);
        let kept = &replay.tracks["a"];
        assert_eq!(kept.title, "Renamed");
        assert_eq!(kept.album_id(), Some("MPa"));
        assert_eq!(kept.artists[0].id.as_deref(), Some("UCa"));
        assert_eq!(kept.thumb, full.thumb);
    }

    #[test]
    fn tracks_days_hours_streaks_and_milestones() {
        let mut replay = Replay::default();
        let x = song("a", &[(Some("UCx"), "X")], None);
        replay.record(&x, Duration::from_secs(600), moment(2026, 11, 3, 21));
        replay.record_at(&x, 0, Duration::from_secs(60), moment(2026, 11, 3, 21));
        replay.record(
            &song("b", &[], None),
            Duration::from_secs(120),
            moment(2026, 11, 1, 0),
        );
        replay.record(
            &song("c", &[], None),
            Duration::from_secs(6000),
            moment(2026, 10, 3, 21),
        );
        assert_eq!(replay.minutes_by_day(NOVEMBER), [2, 0, 11]);
        let mut hours = [0; 24];
        hours[0] = 2;
        hours[21] = 11;
        assert_eq!(
            replay
                .period_times(ReplayPeriod::Month(NOVEMBER), EPOCH)
                .hours,
            hours
        );
        hours[21] = 111;
        assert_eq!(
            replay.period_times(ReplayPeriod::AllTime, EPOCH).hours,
            hours
        );

        // Round-trip preserves days, hours and since.
        let round: Replay = serde_json::from_str(&serde_json::to_string(&replay).unwrap()).unwrap();
        assert_eq!(round.minutes_by_day(NOVEMBER), [2, 0, 11]);
        assert_eq!(
            round.period_times(ReplayPeriod::AllTime, EPOCH).hours,
            hours
        );
        assert_eq!(
            round.since(),
            Some(moment(2026, 10, 3, 21).unix_timestamp())
        );

        // Legacy file lacking days/hours still reads cleanly.
        let legacy = r#"{"months":[{"month":{"year":2026,"month":11},"songs":{"a":{"plays":1,"ms":600000}},"total":{"plays":1,"ms":600000}}],"tracks":{}}"#;
        let old: Replay = serde_json::from_str(legacy).unwrap();
        assert!(old.minutes_by_day(NOVEMBER).is_empty());
        assert_eq!(
            old.period_times(ReplayPeriod::AllTime, EPOCH).hours,
            [0; 24]
        );
        assert!(
            old.since().is_some(),
            "legacy file infers since from oldest month"
        );

        let with_empty_imports = r#"{"months":[{"month":{"year":2026,"month":11},"songs":{},"total":{"plays":0,"ms":0}}],"tracks":{},"imports":[]}"#;
        let fresh: Replay = serde_json::from_str(with_empty_imports).unwrap();
        assert!(
            fresh.since().is_none(),
            "imports key means no legacy backfill"
        );

        // Streaks across month and year boundaries.
        let mut streaks = Replay::default();
        for dt in [
            moment(2025, 12, 30, 12),
            moment(2025, 12, 31, 12),
            moment(2026, 1, 1, 12),
            moment(2026, 1, 5, 12),
            moment(2026, 1, 6, 12),
        ] {
            streaks.record(&x, Duration::from_secs(60), dt);
        }
        let m_yesterday = streaks.milestones(date(2026, 1, 7), 5);
        assert_eq!(m_yesterday.streak, 2, "unbroken until today's first play");
        assert_eq!(m_yesterday.longest_streak, 3, "spans new year");
        assert_eq!(streaks.milestones(date(2026, 1, 8), 5).streak, 0);

        // Milestone steps (plays, hours, yearly top artists).
        let mut steps = Replay::default();
        for _ in 0..30 {
            steps.record(&x, Duration::from_secs(1200), moment(2026, 11, 10, 12));
            steps.record(&x, Duration::from_secs(1200), moment(2026, 10, 10, 12));
        }
        let y = song("b", &[(Some("UCy"), "Y")], None);
        for _ in 0..9 {
            steps.record(&y, Duration::from_secs(60), moment(2025, 3, 10, 12));
        }
        let m = steps.milestones(date(2026, 11, 10), 5);
        assert_eq!(m.songs.len(), 1, "9 plays reach no step");
        assert_eq!(m.songs[0].track.id, "a");
        assert_eq!(m.songs[0].plays, 50, "60 plays lands on the 50-play step");
        assert_eq!(m.hours, Some(10), "20 hours lands on the 10-hour step");
        assert_eq!(
            m.top_artists.iter().map(|y| y.year).collect::<Vec<_>>(),
            [2026, 2025]
        );
        assert_eq!(m.top_artists[0].artist.id, "UCx");
    }

    #[test]
    fn imported_plays_use_the_offset_of_their_own_season() {
        // A zone an hour ahead from April to October.
        let summer: OffsetAt = |dt| {
            let hours = i8::from((4..=10).contains(&u8::from(dt.month())));
            time::UtcOffset::from_hms(hours, 0, 0).unwrap()
        };
        let mut replay = Replay::default();
        let read = history_from(&[
            spotify_entry("A", 60_000, "2026-07-01T23:30:00Z"),
            spotify_entry("A", 60_000, "2026-01-15T12:01:00Z"),
        ]);
        assert!(replay.merge_imported(&read, &HashMap::new(), summer));
        let hours = replay.period_times(ReplayPeriod::AllTime, EPOCH).hours;
        assert_eq!((hours[0], hours[12], hours[23]), (1, 1, 0));
        assert_eq!(
            replay.minutes_by_day(month(2026, 7))[1],
            1,
            "the 2nd, not the 1st"
        );
    }

    #[test]
    fn imports_history_dedups_spans_and_keeps_unmatched_time() {
        let mut replay = Replay::default();
        let read = history_from(&[
            spotify_entry("A", 200_000, "2026-11-10T12:03:20Z"),
            spotify_entry("A", 200_000, "2026-11-11T12:03:20Z"),
            spotify_entry("B", 100_000, "2026-11-12T21:01:40Z"),
        ]);
        let ranked = replay.importable(&read, UTC);
        let titles: Vec<&str> = ranked.songs().iter().map(|s| s.title.as_str()).collect();
        assert_eq!(titles, ["A", "B"], "most played first");

        let a = song("a", &[(Some("UCb"), "Band")], None);
        let found = HashMap::from([(SongKey::from_row(&ranked.songs()[0]), a)]);
        assert!(replay.merge_imported(&read, &found, UTC));
        let summary = replay.summary(ReplayPeriod::AllTime, 5);
        assert_eq!(ids(&summary.songs), ["a"]);
        assert_eq!(summary.plays, 3, "unmatched play counts in total");
        assert_eq!(summary.minutes, 8);
        assert_eq!(
            replay.minutes_by_day(NOVEMBER),
            [0, 0, 0, 0, 0, 0, 0, 0, 0, 3, 3, 2]
        );
        assert_eq!(
            replay.period_times(ReplayPeriod::AllTime, EPOCH).hours[21],
            2
        );
        assert!(replay.since().is_none(), "imports don't set since");
        assert!(
            !replay.merge_imported(&read, &found, UTC),
            "re-importing the same file adds nothing"
        );

        // Last.fm overlaps Spotify spans.
        let mut scrobbles = ListeningHistory::with_source(HistorySource::LastFm);
        scrobbles.append("A", "Band", "", moment(2026, 11, 11, 12).unix_timestamp());
        scrobbles.append("C", "Band", "", moment(2026, 11, 20, 12).unix_timestamp());
        let imp = replay.importable(&scrobbles, UTC);
        assert_eq!(
            imp.plays().iter().map(|p| p.at).collect::<Vec<_>>(),
            [moment(2026, 11, 20, 12).unix_timestamp()]
        );

        // Lily's own plays cut off Takeout/Last.fm, but never Spotify.
        let mut own = Replay::default();
        own.record(
            &song("x", &[], None),
            Duration::from_secs(60),
            moment(2026, 11, 20, 12),
        );
        let takeout_json = br#"[
            {"header": "YouTube Music", "title": "Watched Song", "titleUrl": "https://music.youtube.com/watch?v=abc", "subtitles": [{"name": "Band"}], "time": "2026-11-10T12:00:00Z"},
            {"header": "YouTube Music", "title": "Watched Song", "titleUrl": "https://music.youtube.com/watch?v=abc", "subtitles": [{"name": "Band"}], "time": "2026-11-25T12:00:00Z"}
        ]"#;
        let mut takeout = ListeningHistory::new();
        assert!(takeout.read(takeout_json));
        assert_eq!(
            own.importable(&takeout, UTC).plays().len(),
            1,
            "play after since is skipped"
        );
        let spotify_after = history_from(&[spotify_entry("Song", 60_000, "2026-11-25T12:01:00Z")]);
        assert_eq!(
            own.importable(&spotify_after, UTC).plays().len(),
            1,
            "Lily never plays into Spotify"
        );
        assert_eq!(
            own.scrobble_window(moment(2026, 12, 1, 0))
                .map(|(_, to)| to),
            Some(moment(2026, 11, 20, 12).unix_timestamp())
        );

        // Gap between two distant plays allows a middle file later.
        let mut gapped = Replay::default();
        let two = history_from(&[
            spotify_entry("A", 60_000, "2026-01-10T12:01:00Z"),
            spotify_entry("A", 60_000, "2026-03-10T12:01:00Z"),
        ]);
        assert!(gapped.merge_imported(&two, &HashMap::new(), UTC));
        let middle = history_from(&[spotify_entry("A", 60_000, "2026-02-10T12:01:00Z")]);
        assert_eq!(gapped.importable(&middle, UTC).plays().len(), 1);

        // Takeout unmatched plays borrow the average length of matched songs.
        let mut avg_replay = Replay::default();
        let takeout_two = br#"[
            {"header": "YouTube Music", "title": "Watched A", "titleUrl": "https://music.youtube.com/watch?v=1", "subtitles": [{"name": "Band"}], "time": "2026-11-10T12:00:00Z"},
            {"header": "YouTube Music", "title": "Watched B", "titleUrl": "https://music.youtube.com/watch?v=2", "subtitles": [{"name": "Band"}], "time": "2026-11-10T12:05:00Z"}
        ]"#;
        let mut h_two = ListeningHistory::new();
        assert!(h_two.read(takeout_two));
        let found_a = HashMap::from([(
            SongKey::from_row(&h_two.songs()[0]),
            Track {
                duration: Some(240),
                ..song("a", &[], None)
            },
        )]);
        assert!(avg_replay.merge_imported(&h_two, &found_a, UTC));
        assert_eq!(
            avg_replay.summary(ReplayPeriod::AllTime, 5).minutes,
            8,
            "unmatched B borrows A's 4-minute length"
        );

        // Sparse-map hours JSON and `Plays::count_at` / `heard_at` preserve day & hour.
        let sparse = r#"{"months":[{"month":{"year":2026,"month":11},"songs":{},"total":{"plays":1,"ms":120000},"hours":{"9":{"plays":1,"ms":120000}}}],"tracks":{},"imports":[]}"#;
        let parsed: Replay = serde_json::from_str(sparse).unwrap();
        assert_eq!(
            parsed.period_times(ReplayPeriod::AllTime, EPOCH).hours[9],
            2
        );

        let mut buffered = Plays::default();
        buffered.count_at(
            &song("p", &[], None),
            Duration::from_secs(120),
            moment(2026, 11, 4, 8),
        );
        buffered.heard_at("p", Duration::from_secs(60), moment(2026, 11, 4, 8));
        let mut merged = Replay::default();
        merged.merge(&buffered);
        assert_eq!(merged.minutes_by_day(NOVEMBER), [0, 0, 0, 3]);
        assert_eq!(
            merged
                .period_times(ReplayPeriod::Month(NOVEMBER), EPOCH)
                .hours[8],
            3
        );
        assert_eq!(
            merged.since(),
            Some(moment(2026, 11, 4, 8).unix_timestamp())
        );
    }

    static FILE_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn rewrites_hold_the_written_copy_and_skip_unchanged_writes() {
        let _serial = lock(&FILE_TEST_LOCK);
        let dir = std::env::temp_dir().join(format!("lily-replay-rewrite-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("replay.json");
        *lock(&FILE) = None;
        let mut plays = Plays::default();
        let track = song("a", &[(Some("UCa"), "A")], None);
        plays.count(&track, NOVEMBER, Duration::from_secs(30));
        *lock(&UNSAVED) = plays;
        let portrait = HashMap::from([(
            "UCa".to_owned(),
            "https://lh3.googleusercontent.com/a=w240-h240".to_owned(),
        )]);
        let held_stamp = || lock(&FILE).as_ref().map(|(_, stamp, _)| stamp.clone());

        assert!(save_artist_thumbnails(&file, &portrait).unwrap());
        assert!(
            lock(&UNSAVED).is_empty(),
            "the waiting plays went in with it"
        );
        let stamp = replay_stamp(&file);
        assert_eq!(
            held_stamp(),
            Some(stamp.clone()),
            "the written copy is held"
        );
        let summary = read(&file).unwrap().summary(ReplayPeriod::AllTime, 5);
        assert_eq!(summary.plays, 1);
        assert!(summary.artists[0].thumb.is_some());

        assert!(!save_artist_thumbnails(&file, &portrait).unwrap());
        assert_eq!(replay_stamp(&file), stamp, "nothing new, nothing written");
        assert_eq!(held_stamp(), Some(stamp), "and the copy kept");

        *lock(&FILE) = None;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plays_since_the_last_save_join_the_file() {
        let _serial = lock(&FILE_TEST_LOCK);
        let dir = std::env::temp_dir().join(format!("lily-replay-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("replay.json");
        let saved = || {
            let replay = load(&file).unwrap();
            replay.summary(ReplayPeriod::AllTime, 5).plays
        };
        let a = || {
            let mut plays = Plays::default();
            plays.count(&song("a", &[], None), NOVEMBER, Duration::from_secs(30));
            plays
        };
        Replay::hand_over(a());
        Replay::hand_over(Plays::default());
        assert_eq!(saved(), 1, "handed over and on its way");
        save(&file).unwrap();
        assert_eq!(saved(), 1, "in the file once");

        let mut later = Plays::default();
        later.heard("a", NOVEMBER, Duration::from_secs(90));
        later.count(&song("b", &[], None), NOVEMBER, Duration::ZERO);
        Replay::hand_over(later);
        let summary = load(&file).unwrap().summary(ReplayPeriod::AllTime, 5);
        assert_eq!((ids(&summary.songs), summary.plays), (vec!["a", "b"], 2));
        assert_eq!(summary.minutes, 2);

        assert!(save(&dir.join("missing").join("replay.json")).is_err());
        assert_eq!(saved(), 2, "a failed save keeps them");
        save(&file).unwrap();
        assert_eq!(saved(), 2);

        std::fs::write(&file, "{").unwrap();
        Replay::hand_over(a());
        save(&file).unwrap();
        let set_aside: Vec<_> = (std::fs::read_dir(&dir).unwrap().flatten())
            .filter(|entry| {
                let name = entry.file_name();
                name.to_string_lossy().starts_with("replay.unreadable-")
            })
            .map(|entry| std::fs::read(entry.path()).unwrap())
            .collect();
        assert_eq!(set_aside, [b"{"], "set aside rather than saved over");
        assert_eq!(saved(), 3, "the WAL's plays weren't in it, so they stay");

        Replay::hand_over(a());
        clear(&file).unwrap();
        assert!(!file.exists());
        assert_eq!(saved(), 0, "those waiting go too");
        save(&file).unwrap();
        assert!(!file.exists(), "and aren't written back");
        clear(&file).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_waits_for_file_lock_even_when_unsaved_is_empty() {
        let _serial = lock(&FILE_TEST_LOCK);
        let dir = std::env::temp_dir().join(format!("lily-replay-barrier-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("replay.json");
        *lock(&UNSAVED) = Plays::default();

        let guard = lock(&FILE);
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let entered = std::sync::Arc::new(std::sync::Barrier::new(2));
        let done_bg = std::sync::Arc::clone(&done);
        let entered_bg = std::sync::Arc::clone(&entered);
        let file_bg = file.clone();
        let handle = std::thread::spawn(move || {
            entered_bg.wait();
            save(&file_bg).unwrap();
            done_bg.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        entered.wait();
        std::thread::sleep(Duration::from_millis(20));
        assert!(!done.load(std::sync::atomic::Ordering::SeqCst));
        drop(guard);
        handle.join().unwrap();
        assert!(done.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!file.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn day_ranges_sum_across_month_end_and_quiet_days() {
        let mut replay = Replay::default();
        replay.record(
            &song("a", &[], None),
            Duration::from_secs(120),
            moment(2026, 10, 31, 23),
        );
        for _ in 0..2 {
            replay.record(
                &song("b", &[], None),
                Duration::from_secs(60),
                moment(2026, 11, 1, 0),
            );
        }
        replay.record(
            &song("c", &[], None),
            Duration::from_secs(60),
            moment(2026, 11, 3, 12),
        );

        // reversed bounds still normalise to Oct 31..=Nov 1
        let edge = ReplayPeriod::Days(ReplayDays::new(date(2026, 11, 1), date(2026, 10, 31)));
        let summary = replay.summary(edge, 5);
        assert!(!summary.partial);
        assert_eq!(summary.plays, 3);
        assert_eq!(summary.minutes, 4);
        assert_eq!(ids(&summary.songs), ["b", "a"]);
        assert_eq!(replay.period_times(edge, EPOCH).hours, [0; 24]);

        let quiet = ReplayPeriod::Days(ReplayDays::single(date(2026, 11, 2)));
        let quiet_summary = replay.summary(quiet, 5);
        assert!(!quiet_summary.partial);
        assert_eq!(quiet_summary.plays, 0);
        assert_eq!(quiet_summary.minutes, 0);
        assert!(quiet_summary.songs.is_empty());
    }

    #[test]
    fn weekdays_are_monday_first_in_local_time() {
        let mut replay = Replay::default();
        let a = song("a", &[], None);
        // At UTC+2 these are 23:00 on Sunday 29 Nov and midnight starting Monday 30 Nov.
        let east = time::UtcOffset::from_hms(2, 0, 0).unwrap();
        let sunday = moment(2026, 11, 29, 21).to_offset(east);
        let monday = moment(2026, 11, 29, 22).to_offset(east);
        replay.record(&a, Duration::from_secs(120), sunday);
        replay.record(&a, Duration::from_secs(180), monday);
        replay.record(&a, Duration::from_secs(240), moment(2026, 12, 1, 9));
        let week = |period| replay.period_times(period, moment(2026, 12, 13, 12)).week;
        assert_eq!(week(ReplayPeriod::AllTime), [3, 4, 0, 0, 0, 0, 2]);
        assert_eq!(week(ReplayPeriod::Month(NOVEMBER)), [3, 0, 0, 0, 0, 0, 2]);
        let range = ReplayDays::new(date(2026, 11, 30), date(2026, 12, 1));
        assert_eq!(week(ReplayPeriod::Days(range)), [3, 4, 0, 0, 0, 0, 0]);
        assert_eq!(week(ReplayPeriod::Year(2025)), [0; 7]);
    }

    #[test]
    fn top_artist_run_breaks_on_a_gap() {
        let x = song("a", &[(Some("UCx"), "X")], None);
        let other_x = song("b", &[(Some("UCx2"), "x")], None);
        let y = song("c", &[(Some("UCy"), "Y")], None);
        let a = song("d", &[(Some("UCa"), "A")], None);
        let run = |replay: &Replay, m| replay.top_artist_run(date(2026, m, 15));

        let mut replay = Replay::default();
        for m in [1, 2, 4] {
            play(&mut replay, &x, 2, 60, month(2026, m));
        }
        assert_eq!(run(&replay, 4), None, "a single month is no run");
        play(&mut replay, &other_x, 2, 60, month(2026, 5));
        assert_eq!(
            run(&replay, 5),
            Some(("x".into(), 2)),
            "by name, broken by March"
        );
        assert_eq!(
            run(&replay, 6),
            Some(("x".into(), 2)),
            "last month still counts"
        );
        assert_eq!(run(&replay, 7), None, "the latest month is too old");
        play(&mut replay, &x, 2, 60, month(2026, 3));
        assert_eq!(run(&replay, 5), Some(("x".into(), 5)), "the gap filled");

        // A tie goes the way the ranking orders it, by name.
        let mut tied = replay.clone();
        play(&mut tied, &x, 2, 60, month(2026, 6));
        play(&mut tied, &y, 2, 60, month(2026, 6));
        assert_eq!(run(&tied, 6), Some(("X".into(), 6)));
        play(&mut replay, &a, 2, 60, month(2026, 6));
        play(&mut replay, &x, 2, 60, month(2026, 6));
        assert_eq!(run(&replay, 6), None, "A ties and ranks first");
        play(&mut replay, &y, 3, 60, month(2026, 7));
        assert_eq!(run(&replay, 7), None, "a new top artist");
    }

    #[test]
    fn change_needs_a_whole_earlier_period() {
        let a = song("a", &[], None);
        let mut replay = Replay::default();
        replay.record(&a, Duration::from_secs(3600), moment(2026, 10, 10, 12));
        replay.record(&a, Duration::from_secs(5400), moment(2026, 11, 10, 12));
        let now = moment(2026, 12, 15, 12);
        let change = |replay: &Replay, period| replay.period_times(period, now).change;
        let nov = ReplayPeriod::Month(NOVEMBER);
        assert_eq!(
            change(&replay, nov),
            None,
            "Lily's first play came after 2 Oct"
        );
        replay.record(&a, Duration::from_secs(60), moment(2026, 9, 20, 12));
        assert_eq!(change(&replay, nov), Some((0.5, 30)));
        assert_eq!(change(&replay, ReplayPeriod::AllTime), None);
        let last_week = ReplayDays::new(date(2026, 11, 25), date(2026, 11, 30));
        assert_eq!(
            change(&replay, ReplayPeriod::Days(last_week)),
            None,
            "under a week"
        );
        // December so far is 14 days, against 17 Nov to 30 Nov.
        replay.record(&a, Duration::from_secs(600), moment(2026, 12, 5, 12));
        let dec = ReplayPeriod::Month(month(2026, 12));
        assert_eq!(change(&replay, dec), None, "nothing before");

        // Without Lily's own first play, as with only imported history.
        let mut imported = Replay::default();
        play(&mut imported, &a, 1, 3600, month(2026, 10));
        play(&mut imported, &a, 1, 5400, NOVEMBER);
        assert_eq!(change(&imported, nov), None);

        // Time in no day may have fallen in either period.
        play(&mut replay, &a, 1, 600, NOVEMBER);
        assert_eq!(change(&replay, nov), None);
    }

    #[test]
    fn legacy_file_without_daily_shows_minutes_only_and_round_trips() {
        let legacy = r#"{"months":[{"month":{"year":2026,"month":11},"songs":{"a":{"plays":1,"ms":600000}},"total":{"plays":1,"ms":600000},"days":{"1":{"plays":1,"ms":600000}}}],"tracks":{"a":{"id":"a","title":"Song a"}}}"#;
        let mut replay: Replay = serde_json::from_str(legacy).unwrap();
        let first = ReplayPeriod::Days(ReplayDays::single(date(2026, 11, 1)));
        let second = ReplayPeriod::Days(ReplayDays::single(date(2026, 11, 2)));
        let both = ReplayPeriod::Days(ReplayDays::new(date(2026, 11, 1), date(2026, 11, 2)));

        let old = replay.summary(first, 5);
        assert!(old.partial);
        assert_eq!(old.minutes, 10);
        assert_eq!(old.plays, 0);
        assert!(old.songs.is_empty());

        replay.record(
            &song("b", &[], None),
            Duration::from_secs(60),
            moment(2026, 11, 2, 12),
        );
        let day2 = replay.summary(second, 5);
        assert!(!day2.partial);
        assert_eq!(ids(&day2.songs), ["b"]);

        let spanning = replay.summary(both, 5);
        assert!(spanning.partial);
        assert_eq!(spanning.minutes, 11);
        assert_eq!(spanning.plays, 0);
        assert!(spanning.songs.is_empty());

        let saved: Replay = serde_json::from_str(&serde_json::to_string(&replay).unwrap()).unwrap();
        let reloaded = saved.summary(second, 5);
        assert!(!reloaded.partial);
        assert_eq!(reloaded.plays, 1);
        assert_eq!(ids(&reloaded.songs), ["b"]);

        // duplicate day keys in a corrupt file must not panic and keep the first entry
        let jd = date(2026, 11, 2).to_julian_day();
        let dup_json = format!(
            r#"{{"months":[{{"month":{{"year":2026,"month":11}},"songs":{{"b":{{"plays":1,"ms":60000}}}},"total":{{"plays":1,"ms":60000}},"days":{{"2":{{"plays":1,"ms":60000}}}}}}],"daily":[{{"day":{jd},"songs":{{"b":{{"plays":1,"ms":60000}}}},"total":{{"plays":1,"ms":60000}}}},{{"day":{jd},"songs":{{"x":{{"plays":9,"ms":900000}}}},"total":{{"plays":9,"ms":900000}}}}],"tracks":{{"b":{{"id":"b","title":"Song b"}}}}}}"#
        );
        let dup: Replay = serde_json::from_str(&dup_json).unwrap();
        let dup_summary = dup.summary(second, 5);
        assert!(!dup_summary.partial);
        assert_eq!(dup_summary.plays, 1);
        assert_eq!(ids(&dup_summary.songs), ["b"]);
    }

    #[test]
    fn daily_prunes_past_days_kept_and_oldest_kept_date_matches_months_kept() {
        let mut replay = Replay::default();
        let start = date(2026, 1, 1);
        let at_offset = |days: i64| {
            (start + time::Duration::days(days))
                .with_hms(12, 0, 0)
                .unwrap()
                .assume_utc()
        };
        replay.record(
            &song("old", &[], None),
            Duration::from_secs(60),
            at_offset(0),
        );
        replay.record(
            &song("a", &[], None),
            Duration::from_secs(60),
            at_offset(DAYS_KEPT as i64 - 1),
        );
        assert_eq!(replay.daily.len(), 2);

        replay.record(
            &song("a", &[], None),
            Duration::from_secs(60),
            at_offset(DAYS_KEPT as i64),
        );
        assert_eq!(replay.daily.len(), 2);

        let pruned = replay.summary(ReplayPeriod::Days(ReplayDays::single(start)), 5);
        assert!(pruned.partial);
        assert_eq!(pruned.minutes, 1);

        let before = replay.summary(
            ReplayPeriod::Days(ReplayDays::new(date(2025, 12, 20), start)),
            5,
        );
        assert!(before.partial);
        assert_eq!(before.minutes, 1);
        assert!(replay.tracks.contains_key("old"));

        assert_eq!(oldest_kept_date(date(2026, 12, 11)), date(2024, 1, 1));
        assert_eq!(oldest_kept_date(date(2026, 1, 15)), date(2023, 2, 1));
    }

    #[test]
    fn merge_preserves_daily_and_guards_missing_months() {
        let mut saved = Replay::default();
        saved.record(
            &song("a", &[], None),
            Duration::from_secs(60),
            moment(2026, 11, 2, 10),
        );

        let mut early = Plays::default();
        early.count_at(
            &song("b", &[], None),
            Duration::from_secs(60),
            moment(2026, 11, 2, 11),
        );
        let mut later = Plays::default();
        later.count_at(
            &song("b", &[], None),
            Duration::from_secs(60),
            moment(2026, 11, 2, 12),
        );
        later.absorb(early);
        saved.merge(&later);

        // follow-up heard_at without tracks still adds time into daily
        let mut extra = Plays::default();
        extra.heard_at("a", Duration::from_secs(120), moment(2026, 11, 2, 10));
        saved.merge(&extra);

        let day = ReplayPeriod::Days(ReplayDays::single(date(2026, 11, 2)));
        let summary = saved.summary(day, 5);
        assert!(!summary.partial);
        assert_eq!(summary.plays, 3);
        assert_eq!(summary.minutes, 5);
        assert_eq!(ids(&summary.songs), ["b", "a"]);

        // time-only play for a month not in self.months must not create a dangling daily entry
        let mut stray = Plays::default();
        stray.heard_at("a", Duration::from_secs(60), moment(2026, 12, 1, 0));
        saved.merge(&stray);
        let dec1 = ReplayPeriod::Days(ReplayDays::single(date(2026, 12, 1)));
        let dec_summary = saved.summary(dec1, 5);
        assert!(!dec_summary.partial);
        assert_eq!(dec_summary.plays, 0);
        assert_eq!(dec_summary.minutes, 0);
    }

    #[test]
    fn imported_recent_range_keeps_daily_and_unmatched_totals() {
        let mut replay = Replay::default();
        let read = history_from(&[
            spotify_entry("A", 200_000, "2026-11-10T12:03:20Z"),
            spotify_entry("A", 200_000, "2026-11-11T12:03:20Z"),
            spotify_entry("B", 100_000, "2026-11-12T21:01:40Z"),
            spotify_entry("Old", 120_000, "2026-06-01T12:02:00Z"),
        ]);
        let ranked = replay.importable(&read, UTC);
        let a_row = ranked.songs().iter().find(|r| r.title == "A").unwrap();
        let found = HashMap::from([(
            SongKey::from_row(a_row),
            song("a", &[(Some("UCb"), "Band")], None),
        )]);
        assert!(replay.merge_imported(&read, &found, UTC));

        let recent = ReplayPeriod::Days(ReplayDays::new(date(2026, 11, 10), date(2026, 11, 12)));
        let summary = replay.summary(recent, 5);
        assert!(!summary.partial);
        assert_eq!(summary.plays, 3);
        assert_eq!(summary.minutes, 8);
        assert_eq!(ids(&summary.songs), ["a"]);

        // play older than DAYS_KEPT before the latest imported play keeps minutes only
        let old = ReplayPeriod::Days(ReplayDays::single(date(2026, 6, 1)));
        let old_summary = replay.summary(old, 5);
        assert!(old_summary.partial);
        assert_eq!(old_summary.minutes, 2);
        assert!(old_summary.songs.is_empty());
    }

    #[test]
    fn evicted_month_song_stays_in_tracks_while_held_by_daily() {
        let mut replay = Replay::default();
        // s0 alone on the 1st, the rest spread so no day reaches SONGS_PER_DAY
        for n in 0..SONGS_PER_MONTH as u64 {
            let day = if n == 0 { 1 } else { 2 + (n % 27) as u8 };
            let track = song(&format!("s{n}"), &[], None);
            for _ in 0..2 {
                replay.record(&track, Duration::from_secs(n + 1), moment(2026, 6, day, 12));
            }
        }
        let new = song("new", &[], None);
        replay.record(&new, Duration::from_secs(60), moment(2026, 6, 2, 12));
        assert_eq!(replay.months[0].songs.len(), SONGS_PER_MONTH);
        assert!(!replay.months[0].songs.contains_key("s0"));
        assert!(replay.tracks.contains_key("s0"));

        let day = ReplayPeriod::Days(ReplayDays::single(date(2026, 6, 1)));
        let summary = replay.summary(day, 5);
        assert!(!summary.partial);
        assert_eq!(ids(&summary.songs), ["s0"]);

        // once daily ages out past DAYS_KEPT, the evicted song drops from tracks too
        let later = (date(2026, 6, 1) + time::Duration::days(DAYS_KEPT as i64))
            .with_hms(12, 0, 0)
            .unwrap()
            .assume_utc();
        replay.record(&song("later", &[], None), Duration::from_secs(60), later);
        assert!(!replay.tracks.contains_key("s0"));
    }

    #[test]
    fn a_day_caps_its_songs_but_keeps_its_total() {
        let mut replay = Replay::default();
        for n in 0..=SONGS_PER_DAY as u64 {
            let track = song(&format!("d{n}"), &[], None);
            replay.record(&track, Duration::from_secs(n + 1), moment(2026, 6, 1, 12));
        }
        assert_eq!(replay.daily[0].songs.len(), SONGS_PER_DAY);
        assert!(!replay.daily[0].songs.contains_key("d0"));
        let day = ReplayPeriod::Days(ReplayDays::single(date(2026, 6, 1)));
        let summary = replay.summary(day, 5);
        assert!(!summary.partial);
        assert_eq!(summary.plays, SONGS_PER_DAY as u64 + 1);
    }

    #[test]
    fn a_future_day_neither_joins_nor_moves_the_window() {
        let mut replay = Replay::default();
        let today = date(2026, 6, 10).to_julian_day();
        let tally = Tally {
            plays: 1,
            ms: 60_000,
        };
        let track = song("a", &[], None);
        let songs = HashMap::from([("a".to_owned(), tally)]);
        replay.add_day(today - 5, today, tally, &songs, |_| Some(&track));
        replay.add_day(today + 400, today, tally, &songs, |_| Some(&track));
        assert_eq!(replay.daily.len(), 1);

        // one written by a clock set ahead no longer pushes real days out
        replay.daily.insert(
            0,
            DayPlays {
                day: today + 400,
                songs: HashMap::new(),
                total: tally,
            },
        );
        replay.add_day(today, today, tally, &songs, |_| Some(&track));
        assert_eq!(replay.daily.len(), 3);
    }

    #[test]
    fn a_backup_must_be_an_object_with_real_dates() {
        assert!(serde_json::from_str::<Replay>("[]").is_err());
        let odd = r#"{"months":[{"month":{"year":2026,"month":13},"songs":{},"total":{"plays":1,"ms":1}},{"month":{"year":2026,"month":5},"songs":{},"total":{"plays":1,"ms":1},"days":{"0":{"plays":1,"ms":1},"7":{"plays":1,"ms":1}}}],"imports":[]}"#;
        let replay: Replay = serde_json::from_str(odd).unwrap();
        assert_eq!(replay.months.len(), 1);
        assert_eq!(
            replay.months[0].days.keys().copied().collect::<Vec<_>>(),
            [7]
        );
    }

    #[test]
    fn artist_stats_read_again_once_the_file_changes() {
        let _serial = lock(&FILE_TEST_LOCK);
        *lock(&UNSAVED) = Plays::default();
        let dir = std::env::temp_dir().join(format!("lily-replay-artist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("replay.json");
        let x = song("x", &[(Some("UCx"), "X")], None);
        let plays = || artist_stats(&file, "UCx", "X", 5).unwrap().map(|a| a.plays);

        let mut replay = Replay::default();
        replay.record(&x, Duration::from_secs(60), moment(2026, 6, 1, 12));
        write(&file, &replay).unwrap();
        assert_eq!(plays(), Some(1));

        let mut pending = Plays::default();
        pending.count_at(&x, Duration::from_secs(60), moment(2026, 6, 1, 13));
        Replay::hand_over(pending);
        assert_eq!(plays(), Some(2));
        save(&file).unwrap();
        assert_eq!(plays(), Some(2));

        *lock(&UNSAVED) = Plays::default();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn artist_stats_lookup_by_id_then_name_with_rank_and_tie_breaks() {
        let mut replay = Replay::default();
        let x = song("a", &[(Some("UCx"), "X")], None);
        let x_bare = song("b", &[(None, "x")], None);
        let y = song("c", &[(Some("UCy"), "Y")], None);
        for _ in 0..3 {
            replay.record(&x, Duration::from_secs(60), moment(2026, 11, 2, 12));
        }
        replay.record(&x_bare, Duration::from_secs(60), moment(2026, 10, 2, 12));
        for _ in 0..5 {
            replay.record(&y, Duration::from_secs(60), moment(2026, 11, 2, 12));
        }

        let mine = replay.artist("UCx", "Someone else", 5).unwrap();
        assert_eq!(mine.plays, 4);
        assert_eq!(mine.minutes, 4);
        assert_eq!(mine.rank, 2);
        assert_eq!(ids(&mine.songs), ["a", "b"]);

        assert_eq!(replay.artist("UCz", "Y", 5).map(|a| a.rank), Some(1));
        assert_eq!(replay.artist("UCz", "Z", 5), None);

        // an ID-less artist with more plays never pushes down ID'd artists' rank
        let nobody = song("n", &[(None, "Nobody")], None);
        for _ in 0..9 {
            replay.record(&nobody, Duration::from_secs(60), moment(2026, 11, 2, 12));
        }
        assert_eq!(replay.artist("UCy", "Y", 5).map(|a| a.rank), Some(1));
        assert_eq!(replay.artist("UCx", "X", 5).map(|a| a.rank), Some(2));
        assert_eq!(
            replay.artist("UCnone", "Nobody", 5).map(|a| a.rank),
            Some(1)
        );

        // equal tallies tie-break alphabetically by artist name then ID, matching AllTime summary
        let alpha = song("t1", &[(Some("UCa"), "Alpha")], None);
        let beta = song("t2", &[(Some("UCb"), "Beta")], None);
        for _ in 0..4 {
            replay.record(&alpha, Duration::from_secs(60), moment(2026, 11, 3, 12));
            replay.record(&beta, Duration::from_secs(60), moment(2026, 11, 3, 12));
        }
        let all = replay.summary(ReplayPeriod::AllTime, 10);
        let artist_ids: Vec<&str> = all.artists.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(artist_ids, ["UCy", "UCa", "UCb", "UCx"]);
        assert_eq!(replay.artist("UCa", "", 5).map(|a| a.rank), Some(2));
        assert_eq!(replay.artist("UCb", "", 5).map(|a| a.rank), Some(3));
        assert_eq!(replay.artist("UCx", "", 5).map(|a| a.rank), Some(4));

        // deterministic ID resolution picks the higher-tally entry when two names share an ID
        let mut shared = Replay::default();
        let alias_lo = song("s1", &[(Some("UCs"), "Alias A")], None);
        let alias_hi = song("s2", &[(Some("UCs"), "Alias B")], None);
        shared.record(&alias_lo, Duration::from_secs(60), moment(2026, 11, 1, 12));
        for _ in 0..3 {
            shared.record(&alias_hi, Duration::from_secs(60), moment(2026, 11, 1, 12));
        }
        let picked = shared.artist("UCs", "Unrelated", 5).unwrap();
        assert_eq!(picked.plays, 3);
        assert_eq!(ids(&picked.songs), ["s2"]);

        // mixed-case ASCII, accented Unicode, CJK, and Greek final sigma all match cleanly
        assert!(eq_lowercased("Daft Punk", "daft punk"));
        assert!(eq_lowercased("daft punk", "daft punk"));
        assert!(!eq_lowercased("Daft Punk", "daft"));
        assert!(!eq_lowercased("Daft", "daft\u{00e9}"));
        assert!(eq_lowercased("Beyoncé", "beyoncé"));
        assert!(eq_lowercased("BEYONCÉ", "beyoncé"));
        assert!(eq_lowercased("東京", "東京"));
        assert!(eq_lowercased("ΟΔΥΣΣΕΥΣ", "οδυσσευς"));
        assert!(!eq_lowercased("ΟΔΥΣΣΕΥΣ", "οδυσσευσ"));

        let mut unicode = Replay::default();
        let bey_upper = song("u1", &[(Some("UCbey"), "BEYONCÉ")], None);
        let bey_mixed = song("u2", &[(None, "Beyoncé")], None);
        let greek_upper = song("g1", &[(Some("UCgr"), "ΟΔΥΣΣΕΥΣ")], None);
        let greek_lower = song("g2", &[(None, "οδυσσευς")], None);
        unicode.record(&bey_upper, Duration::from_secs(60), moment(2026, 11, 1, 12));
        unicode.record(&bey_mixed, Duration::from_secs(60), moment(2026, 11, 2, 12));
        unicode.record(
            &greek_upper,
            Duration::from_secs(60),
            moment(2026, 11, 1, 12),
        );
        unicode.record(
            &greek_lower,
            Duration::from_secs(60),
            moment(2026, 11, 2, 12),
        );
        let bey = unicode.artist("UCbey", "Beyoncé", 5).unwrap();
        assert_eq!(bey.plays, 2);
        assert_eq!(ids(&bey.songs), ["u1", "u2"]);
        let greek = unicode.artist("UCgr", "Οδυσσεύς", 5).unwrap();
        assert_eq!(greek.plays, 2);
        assert_eq!(ids(&greek.songs), ["g1", "g2"]);
    }

    #[test]
    fn restore_clears_unsaved_and_replaces_disk_preserving_daily() {
        let _serial = lock(&FILE_TEST_LOCK);
        *lock(&UNSAVED) = Plays::default();
        let dir = std::env::temp_dir().join(format!("lily-replay-restore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("nested").join("replay.json");

        let mut backup = Replay::default();
        backup.record(
            &song("bak", &[(Some("UCb"), "Bak")], None),
            Duration::from_secs(180),
            moment(2026, 11, 5, 14),
        );

        let mut queued = Plays::default();
        queued.count_at(
            &song("old", &[], None),
            Duration::from_secs(60),
            moment(2026, 11, 6, 9),
        );
        Replay::hand_over(queued);

        restore(&file, &backup).unwrap();
        assert!(file.exists());
        assert!(lock(&UNSAVED).is_empty());

        let loaded = load_strict(&file).unwrap();
        assert_eq!(loaded, backup);
        let day5 = ReplayPeriod::Days(ReplayDays::single(date(2026, 11, 5)));
        let summary = loaded.summary(day5, 5);
        assert!(!summary.partial);
        assert_eq!(summary.plays, 1);
        assert_eq!(summary.minutes, 3);
        assert_eq!(ids(&summary.songs), ["bak"]);

        // saving right after restore must not resurrect cleared unsaved plays
        save(&file).unwrap();
        assert_eq!(load(&file).unwrap(), backup);

        // a second restore replaces existing disk stats wholesale rather than merging
        let mut replacement = Replay::default();
        replacement.record(
            &song("new", &[], None),
            Duration::from_secs(120),
            moment(2026, 11, 7, 10),
        );
        let mut stray = Plays::default();
        stray.count_at(
            &song("stray", &[], None),
            Duration::from_secs(60),
            moment(2026, 11, 7, 11),
        );
        Replay::hand_over(stray);
        restore(&file, &replacement).unwrap();
        let after = load_strict(&file).unwrap();
        assert_eq!(after, replacement);
        let day7 = ReplayPeriod::Days(ReplayDays::single(date(2026, 11, 7)));
        let after_day = after.summary(day7, 5);
        assert!(!after_day.partial);
        assert_eq!(after_day.plays, 1);
        assert_eq!(after_day.minutes, 2);
        assert_eq!(ids(&after_day.songs), ["new"]);

        *lock(&UNSAVED) = Plays::default();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_strict_merges_unsaved_daily_and_errors_on_unreadable_file() {
        let _serial = lock(&FILE_TEST_LOCK);
        *lock(&UNSAVED) = Plays::default();
        let dir = std::env::temp_dir().join(format!("lily-replay-strict-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("replay.json");

        assert!(load_strict(&file).unwrap().is_empty());

        let mut pending = Plays::default();
        pending.count_at(
            &song("u1", &[], None),
            Duration::from_secs(120),
            moment(2026, 11, 4, 9),
        );
        pending.heard_at("u1", Duration::from_secs(60), moment(2026, 11, 4, 9));
        Replay::hand_over(pending);

        let from_unsaved = load_strict(&file).unwrap();
        let day4 = ReplayPeriod::Days(ReplayDays::single(date(2026, 11, 4)));
        let summary = from_unsaved.summary(day4, 5);
        assert!(!summary.partial);
        assert_eq!(summary.plays, 1);
        assert_eq!(summary.minutes, 3);
        assert_eq!(ids(&summary.songs), ["u1"]);
        assert!(!lock(&UNSAVED).is_empty());

        save(&file).unwrap();
        let mut extra = Plays::default();
        extra.count_at(
            &song("u2", &[], None),
            Duration::from_secs(60),
            moment(2026, 11, 4, 10),
        );
        Replay::hand_over(extra);
        let merged = load_strict(&file).unwrap();
        let merged_day = merged.summary(day4, 5);
        assert!(!merged_day.partial);
        assert_eq!(merged_day.plays, 2);
        assert_eq!(merged_day.minutes, 4);
        assert_eq!(ids(&merged_day.songs), ["u1", "u2"]);

        // corrupt json errors without moving the file aside
        std::fs::write(&file, "{").unwrap();
        let err = load_strict(&file).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(std::fs::read(&file).unwrap(), b"{");
        let moved_aside = std::fs::read_dir(&dir).unwrap().flatten().any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("replay.unreadable-")
        });
        assert!(!moved_aside);

        // unreadable I/O path also errors instead of returning empty stats
        let dir_as_file = dir.join("unreadable-dir");
        std::fs::create_dir(&dir_as_file).unwrap();
        assert!(load_strict(&dir_as_file).is_err());

        *lock(&UNSAVED) = Plays::default();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_waits_for_file_lock() {
        let _serial = lock(&FILE_TEST_LOCK);
        *lock(&UNSAVED) = Plays::default();
        let dir =
            std::env::temp_dir().join(format!("lily-replay-restore-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("replay.json");

        let guard = lock(&FILE);
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let entered = std::sync::Arc::new(std::sync::Barrier::new(2));
        let done_bg = std::sync::Arc::clone(&done);
        let entered_bg = std::sync::Arc::clone(&entered);
        let file_bg = file.clone();
        let handle = std::thread::spawn(move || {
            entered_bg.wait();
            restore(&file_bg, &Replay::default()).unwrap();
            done_bg.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        entered.wait();
        std::thread::sleep(Duration::from_millis(20));
        assert!(!done.load(std::sync::atomic::Ordering::SeqCst));
        drop(guard);
        handle.join().unwrap();
        assert!(done.load(std::sync::atomic::Ordering::SeqCst));
        assert!(file.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_restore_preserves_unsaved_plays() {
        let _serial = lock(&FILE_TEST_LOCK);
        *lock(&UNSAVED) = Plays::default();
        let dir =
            std::env::temp_dir().join(format!("lily-replay-restore-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut queued = Plays::default();
        queued.count_at(
            &song("keep", &[(Some("UCk"), "Keep")], None),
            Duration::from_secs(120),
            moment(2026, 11, 8, 15),
        );
        Replay::hand_over(queued);

        let mut backup = Replay::default();
        backup.record(
            &song("bak", &[], None),
            Duration::from_secs(60),
            moment(2026, 11, 5, 10),
        );

        // write failure when the target path is a directory keeps queued plays intact
        let target_dir = dir.join("replay.json");
        std::fs::create_dir(&target_dir).unwrap();
        std::fs::write(target_dir.join("child"), b"1").unwrap();
        assert!(restore(&target_dir, &backup).is_err());
        assert!(!lock(&UNSAVED).is_empty());

        // create_dir_all failure when the parent is a regular file also keeps queued plays
        let blocker = dir.join("not-a-dir");
        std::fs::write(&blocker, b"x").unwrap();
        assert!(restore(&blocker.join("replay.json"), &backup).is_err());
        assert!(!lock(&UNSAVED).is_empty());

        // queued plays and their daily breakdown survive and still save to a valid path
        let real_file = dir.join("ok.json");
        let loaded = load(&real_file).unwrap();
        let day8 = ReplayPeriod::Days(ReplayDays::single(date(2026, 11, 8)));
        let summary = loaded.summary(day8, 5);
        assert!(!summary.partial);
        assert_eq!(summary.plays, 1);
        assert_eq!(summary.minutes, 2);
        assert_eq!(ids(&summary.songs), ["keep"]);

        save(&real_file).unwrap();
        assert!(lock(&UNSAVED).is_empty());
        assert_eq!(
            ids(&load(&real_file)
                .unwrap()
                .summary(ReplayPeriod::AllTime, 5)
                .songs),
            ["keep"]
        );

        *lock(&UNSAVED) = Plays::default();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wal_appends_recovers_corrupt_tail_and_compacts_past_threshold() {
        let _serial = lock(&FILE_TEST_LOCK);
        *lock(&UNSAVED) = Plays::default();
        *lock(&FILE) = None;
        let dir = std::env::temp_dir().join(format!("lily-replay-wal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("replay.json");
        let wal = wal_path(&file);

        // Initial base file, plain JSON so older builds can still read it.
        let mut base = Replay::default();
        base.record(
            &song("base", &[(Some("UCb"), "Base")], None),
            Duration::from_secs(120),
            moment(2026, 11, 1, 10),
        );
        write(&file, &base).unwrap();
        assert!(std::fs::read(&file).unwrap().starts_with(b"{"));
        assert!(!wal.exists());

        // Incremental save appends to WAL without rewriting replay.json.
        let mut p1 = Plays::default();
        p1.count_at(
            &song("w1", &[(Some("UC1"), "One")], None),
            Duration::from_secs(60),
            moment(2026, 11, 2, 11),
        );
        Replay::hand_over(p1);
        save(&file).unwrap();
        assert!(wal.exists());

        // Truncated/corrupt trailing WAL line is cleanly ignored on read.
        let mut raw_wal = std::fs::read(&wal).unwrap();
        raw_wal.extend_from_slice(b"{\"heard\":[truncated");
        std::fs::write(&wal, &raw_wal).unwrap();
        *lock(&FILE) = None;
        let loaded = load(&file).unwrap();
        assert_eq!(loaded.summary(ReplayPeriod::AllTime, 5).plays, 2);

        // Exceeding WAL_COMPACT_BYTES compacts into plain replay.json and removes WAL.
        let mut big = Plays::default();
        for i in 0..400 {
            big.count_at(
                &song(&format!("s{i:04}"), &[(Some("UCm"), "Many")], Some("M")),
                Duration::from_secs(180),
                moment(2026, 11, 3, 12),
            );
        }
        Replay::hand_over(big);
        save(&file).unwrap();
        assert!(!wal.exists(), "WAL compacted into replay.json");
        assert!(std::fs::read(&file).unwrap().starts_with(b"{"));
        *lock(&FILE) = None;
        assert_eq!(
            load(&file).unwrap().summary(ReplayPeriod::AllTime, 5).plays,
            402
        );

        *lock(&UNSAVED) = Plays::default();
        *lock(&FILE) = None;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exit_folds_the_wal_in_and_writes_nothing_when_nothing_waits() {
        let _serial = lock(&FILE_TEST_LOCK);
        *lock(&UNSAVED) = Plays::default();
        *lock(&FILE) = None;
        let dir = std::env::temp_dir().join(format!("lily-replay-fold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("replay.json");
        let (wal, staged) = (wal_path(&file), staged_path(&file));
        let hand_over = |id: &str, day: u8| {
            let mut plays = Plays::default();
            plays.count_at(
                &song(id, &[], None),
                Duration::from_secs(60),
                moment(2026, 11, day, 11),
            );
            Replay::hand_over(plays);
        };

        hand_over("saved", 1);
        save(&file).unwrap();
        assert!(
            wal.exists() && !file.exists(),
            "a save in session only appends"
        );
        hand_over("unsaved", 2);
        store(&file, true).unwrap();
        assert!(!wal.exists() && !staged.exists());
        *lock(&FILE) = None;
        let summary = load(&file).unwrap().summary(ReplayPeriod::AllTime, 5);
        assert_eq!((summary.songs.len(), summary.plays), (2, 2));

        // With no WAL and nothing handed over, the fold doesn't write the file back.
        std::fs::remove_file(&file).unwrap();
        store(&file, true).unwrap();
        assert!(!file.exists() && !wal.exists());

        *lock(&FILE) = None;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cut_short_compaction_counts_each_play_once() {
        let _serial = lock(&FILE_TEST_LOCK);
        *lock(&UNSAVED) = Plays::default();
        let dir = std::env::temp_dir().join(format!("lily-replay-staged-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("replay.json");
        let (wal, staged) = (wal_path(&file), staged_path(&file));
        let mut base = Replay::default();
        base.record(
            &song("base", &[], None),
            Duration::from_secs(120),
            moment(2026, 11, 1, 10),
        );
        let mut play = Plays::default();
        play.count_at(
            &song("w", &[], None),
            Duration::from_secs(60),
            moment(2026, 11, 2, 11),
        );
        let mut merged = base.clone();
        merged.merge(&play);
        let plays = || {
            *lock(&FILE) = None;
            load(&file).unwrap().summary(ReplayPeriod::AllTime, 5).plays
        };

        // Cut before the WAL went: the staged copy never counts. A gzipped base still loads.
        crate::settings::try_write_json_gz(&file, &base).unwrap();
        append_wal(&wal, &play).unwrap();
        try_write_json(&staged, &merged, false).unwrap();
        assert_eq!(plays(), 2);
        assert!(!staged.exists());
        assert_eq!(plays(), 2);

        // Cut after the WAL went: the staged copy moves into place.
        try_write_json(&staged, &merged, false).unwrap();
        std::fs::remove_file(&wal).unwrap();
        assert_eq!(plays(), 2);
        assert!(!staged.exists() && file.exists());
        assert_eq!(plays(), 2);

        // A save finishes a committed copy before its append, so the copy isn't dropped.
        try_write_json(&file, &base, false).unwrap();
        try_write_json(&staged, &merged, false).unwrap();
        *lock(&FILE) = None;
        Replay::hand_over(play);
        save(&file).unwrap();
        assert_eq!(plays(), 3);

        *lock(&FILE) = None;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_full_month_combines_previous_plays_before_ranking_an_import() {
        let mut replay = Replay::default();
        for i in 0..SONGS_PER_MONTH {
            let id = format!("S{i}");
            let plays = if i == 0 { 1 } else { 3 };
            let track = song(&id, &[], None);
            play(&mut replay, &track, plays, 60, NOVEMBER);
        }
        let entries: Vec<String> = ["New", "New", "S0", "S0", "S0"]
            .into_iter()
            .map(|title| spotify_entry(title, 60_000, "2026-11-10T12:01:00Z"))
            .collect();
        let read = history_from(&entries);
        let found: HashMap<SongKey, Track> = read
            .songs()
            .iter()
            .map(|row| (SongKey::from_row(row), song(&row.title, &[], None)))
            .collect();
        assert!(replay.merge_imported(&read, &found, UTC));

        let month = &replay.months[0];
        assert_eq!(
            month.songs.get("S0").copied(),
            Some(Tally {
                plays: 4,
                ms: 240_000
            })
        );
        assert!(!month.songs.contains_key("New"));
        assert_eq!(month.songs.len(), SONGS_PER_MONTH);
        assert_eq!(month.total.plays, SONGS_PER_MONTH as u32 * 3 + 3);
        assert_eq!(
            replay.daily[0].songs.get("New").map(|t| t.plays),
            Some(2),
            "New stays in daily detail even though evicted from month top 300"
        );
    }

    #[test]
    fn non_adjacent_month_batches_keep_order_and_recheck_coverage() {
        let mut replay = Replay::default();
        let first = spotify_entry("January", 60_000, "2026-01-05T12:01:00Z");
        let middle = spotify_entry("Covered", 90_000, "2026-01-12T12:01:30Z");
        let last = spotify_entry("January", 60_000, "2026-01-16T12:01:00Z");
        let other = spotify_entry("February", 120_000, "2026-02-02T12:02:00Z");
        let raw = history_from(&[
            other.clone(),
            first,
            middle.clone(),
            last.clone(),
            other,
            last,
        ]);
        let ranked = replay.importable(&raw, UTC);
        let found: HashMap<SongKey, Track> = ranked
            .songs()
            .iter()
            .map(|row| (SongKey::from_row(row), song(&row.title, &[], None)))
            .collect();
        assert!(replay.merge_imported(&history_from(&[middle]), &HashMap::new(), UTC));

        let fresh = replay.importable(&ranked, UTC);
        assert_eq!(
            fresh
                .songs()
                .iter()
                .map(|s| s.title.as_str())
                .collect::<Vec<_>>(),
            ["January", "February"]
        );
        assert_eq!(
            fresh.plays().iter().map(|p| p.song).collect::<Vec<_>>(),
            [1, 0, 0, 1, 0]
        );
        assert!(replay.merge_imported(&ranked, &found, UTC));
        assert_eq!(
            replay
                .months
                .iter()
                .map(|m| m.total.plays)
                .collect::<Vec<_>>(),
            [2, 4]
        );
        assert_eq!(
            replay.months.iter().map(|m| m.total.ms).collect::<Vec<_>>(),
            [240_000, 270_000]
        );
        assert!(!replay.tracks.contains_key("Covered"));
        assert!(!replay.merge_imported(&ranked, &found, UTC));
    }

    #[test]
    fn artist_portraits_persist_normalise_and_feed_summary_milestones_and_story() {
        let mut replay = Replay::default();
        let now = moment(2026, 11, 15, 12);
        let main = song("a", &[(Some("UCmain"), "Aurora")], None);
        let alias = song("b", &[(Some("UCalias"), "aurora")], None);
        for _ in 0..5 {
            replay.record(&main, Duration::from_secs(180), now);
        }
        replay.record(&alias, Duration::from_secs(180), now);

        let entries = HashMap::from([
            (
                "UCmain".to_owned(),
                "https://lh3.googleusercontent.com/portrait=w1440-h600-p-l90-rj".to_owned(),
            ),
            (
                "UCbadHost".to_owned(),
                "https://evil.example/portrait.jpg".to_owned(),
            ),
            (
                "../escape".to_owned(),
                "https://lh3.googleusercontent.com/escape=w240-h240".to_owned(),
            ),
        ]);
        assert!(replay.store_artist_thumbnails(&entries));
        assert!(
            !replay.store_artist_thumbnails(&HashMap::from([(
                "UCmain".to_owned(),
                "https://lh3.googleusercontent.com/portrait=w1440-h600-p-l90-rj".to_owned(),
            )])),
            "unchanged portrait is a no-op"
        );
        let expected = "https://lh3.googleusercontent.com/portrait=w240-h240-p-l80-rj";
        assert_eq!(replay.artist_thumbnail("UCmain"), Some(expected));
        assert_eq!(replay.artist_thumbnail("UCbadHost"), None);
        assert_eq!(replay.artist_thumbnail("../escape"), None);

        let decoded: Replay =
            serde_json::from_str(&serde_json::to_string(&replay).unwrap()).unwrap();
        let summary = decoded.summary(ReplayPeriod::AllTime, 5);
        assert_eq!(summary.artists[0].id, "UCmain");
        assert_eq!(summary.artists[0].thumb.as_deref(), Some(expected));
        let story = decoded.year_story(2026, now, None).unwrap();
        assert_eq!(story.top_artists[0].channel_id.as_deref(), Some("UCmain"));
        assert_eq!(story.top_artists[0].thumbnail.as_deref(), Some(expected));
        let milestones = decoded.milestones(now.date(), 5);
        assert_eq!(
            milestones.top_artists[0].artist.thumb.as_deref(),
            Some(expected)
        );

        // Decoding sanitises untrusted backups.
        let dirty = r#"{"months":[],"tracks":{},"artistThumbnails":{"UCok":"https://lh3.googleusercontent.com/ok=w1440-h600","UCbad":"https://evil.example/x.jpg","../bad":"https://lh3.googleusercontent.com/a=w240-h240"}}"#;
        let cleaned: Replay = serde_json::from_str(dirty).unwrap();
        assert_eq!(
            cleaned.artist_thumbnail("UCok"),
            Some("https://lh3.googleusercontent.com/ok=w240-h240-p-l80-rj")
        );
        assert_eq!(cleaned.artist_thumbnail("UCbad"), None);
        assert_eq!(cleaned.artist_thumbnail("../bad"), None);
    }

    #[test]
    fn artist_portrait_cache_respects_cap_and_keeps_top_artists() {
        let mut replay = Replay::default();
        let oct = moment(2026, 10, 15, 12);
        let nov = moment(2026, 11, 15, 12);
        let top = song("top", &[(Some("UC000top"), "Top")], None);
        for _ in 0..20 {
            replay.record(&top, Duration::from_secs(60), nov);
        }
        let mut bulk = HashMap::from([(
            "UC000top".to_owned(),
            "https://lh3.googleusercontent.com/top=w240-h240-p-l90-rj".to_owned(),
        )]);
        for i in 0..ARTIST_THUMBNAIL_LIMIT {
            let id = format!("UCref{i}");
            if i < ARTIST_THUMBNAIL_LIMIT - 1 {
                // Split across two months so none of the 499 referenced songs hit SONGS_PER_MONTH.
                let at = if i < 250 { oct } else { nov };
                let s = song(&format!("s{i}"), &[(Some(&id), &format!("R{i}"))], None);
                replay.record(&s, Duration::from_secs(60), at);
            }
            bulk.insert(
                id,
                format!("https://lh3.googleusercontent.com/r{i}=w240-h240-p-l90-rj"),
            );
        }
        assert!(replay.store_artist_thumbnails(&bulk));
        assert_eq!(replay.artist_thumbnails.len(), ARTIST_THUMBNAIL_LIMIT);
        assert!(replay.artist_thumbnail("UC000top").is_some());
        assert_eq!(
            replay.artist_thumbnail(&format!("UCref{}", ARTIST_THUMBNAIL_LIMIT - 1)),
            None,
            "unreferenced artist evicted before referenced ones"
        );

        let noop = replay.store_artist_thumbnails(&HashMap::from([(
            "UCunref".to_owned(),
            "https://lh3.googleusercontent.com/u=w240-h240-p-l90-rj".to_owned(),
        )]));
        assert!(!noop);
        assert_eq!(replay.artist_thumbnail("UCunref"), None);
    }

    #[test]
    fn case_only_duplicate_artists_count_once_and_revisions_track_mutations() {
        let mut replay = Replay::default();
        assert_eq!((replay.bulk_revision(), replay.live_revision()), (0, 0));

        let dup_a = Track {
            id: "b".into(),
            title: "Twin".into(),
            artists: vec![
                ArtistRef {
                    id: None,
                    name: "x".into(),
                },
                ArtistRef {
                    id: Some("UCx".into()),
                    name: "X".into(),
                },
            ],
            ..Default::default()
        };
        let dup_b = Track {
            id: "a".into(),
            ..dup_a.clone()
        };
        replay.record(&dup_a, Duration::from_secs(60), moment(2026, 11, 1, 12));
        replay.record(&dup_b, Duration::from_secs(60), moment(2026, 11, 1, 12));
        assert_eq!(
            replay.bulk_revision(),
            0,
            "live plays do not bump bulk_revision"
        );
        assert_eq!(replay.live_revision(), 2);

        let summary = replay.summary(ReplayPeriod::AllTime, 5);
        assert_eq!(ids(&summary.songs), ["a", "b"]);
        assert_eq!(summary.artists.len(), 1);
        assert_eq!(summary.artists[0].id, "UCx");
        assert_eq!(summary.artists[0].subtitle, "2 plays");

        // Artist portrait store bumps bulk_revision without bumping live_revision.
        let prev_live = replay.live_revision();
        assert!(replay.store_artist_thumbnails(&HashMap::from([(
            "UCx".to_owned(),
            "https://lh3.googleusercontent.com/x=w240-h240".to_owned(),
        )])));
        assert_eq!(replay.bulk_revision(), 1);
        assert_eq!(replay.live_revision(), prev_live);

        // Month rollover eviction past MONTHS_KEPT bumps bulk_revision.
        let mut rolling = Replay::default();
        for n in 0..MONTHS_KEPT {
            let at = moment(2020 + n as i32 / 12, (n % 12) as u8 + 1, 10, 12);
            rolling.record(
                &song(&format!("m{n}"), &[], None),
                Duration::from_secs(60),
                at,
            );
        }
        assert_eq!(rolling.bulk_revision(), 0);
        rolling.record(
            &song("overflow", &[], None),
            Duration::from_secs(60),
            moment(2023, 1, 10, 12),
        );
        assert_eq!(rolling.bulk_revision(), 1);
    }
}
