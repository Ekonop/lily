//! Precomputed per-year Replay story analytics, eras, personas and calendar grids.

use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    ops::RangeInclusive,
};

use super::{
    DayPlays, Replay, SongRank, Tally, lowercase_into, minutes, ranked, unique_song_artists,
};
use crate::api::{self, Track};

/// Ordered slides in a year's Replay story, filtered by what real history supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReplayStorySlide {
    Cover,
    Totals,
    FirstPlay,
    TopSongs,
    TopArtists,
    TopAlbums,
    MonthlyArc,
    BiggestDay,
    Rhythm,
    Consistency,
    Persona,
    Finale,
}

#[cfg(test)]
impl ReplayStorySlide {
    pub const ALL: [Self; 12] = [
        Self::Cover,
        Self::Totals,
        Self::FirstPlay,
        Self::TopSongs,
        Self::TopArtists,
        Self::TopAlbums,
        Self::MonthlyArc,
        Self::BiggestDay,
        Self::Rhythm,
        Self::Consistency,
        Self::Persona,
        Self::Finale,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct YearOverYear {
    /// Fractional delta where `0.24` means 24% more listening than the year before.
    pub change: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RankedSong {
    pub track: Track,
    pub plays: u32,
    pub minutes: u64,
    /// Resized to card edge when available.
    pub thumbnail: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RankedArtist {
    /// Lowercased name key, unique even when two artists share one channel ID.
    pub id: String,
    pub channel_id: Option<String>,
    pub name: String,
    pub plays: u32,
    pub minutes: u64,
    /// Cached artist portrait when known, else strongest track artwork in the year.
    pub thumbnail: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RankedAlbum {
    pub name: String,
    pub artist_name: String,
    pub plays: u32,
    pub minutes: u64,
    pub unique_songs: usize,
    /// Deterministic artwork from this album's strongest track in the year.
    pub thumbnail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OpeningPrecision {
    /// Exact first active day in `month.days` and `daily` holds that day with one song.
    ExactDaySingleTrack,
    /// Exact first active day in `month.days` and `daily` holds multiple songs.
    ExactDayTopTrack,
    /// Exact first active day in `month.days`, with pruned `daily` using that month's top song.
    FirstActiveDayMonthTop,
    /// The earliest active month lacks full day detail, so its top song stands in.
    FirstActiveMonthTop,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OpeningTrack {
    pub track: Track,
    /// `None` only for `FirstActiveMonthTop`.
    pub date: Option<time::Date>,
    /// Month number 1..=12.
    pub month: u8,
    pub thumbnail: Option<String>,
    pub precision: OpeningPrecision,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MonthArc {
    /// Month number 1..=12.
    pub month: u8,
    pub minutes: u64,
    pub plays: u32,
    pub top_track: Option<RankedSong>,
    pub dominant_artist: Option<String>,
    pub(crate) dominant_artist_key: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EraPhase {
    PeakSeason,
    HeavyRotation,
    Exploration,
    ChillPhase,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum EraKind {
    Artist(String),
    Phase(EraPhase),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListeningEra {
    /// Zero to three, also serves as the chapter palette slot index.
    pub id: usize,
    /// Inclusive start month 1..=12.
    pub start_month: u8,
    /// Inclusive end month 1..=12.
    pub end_month: u8,
    pub kind: EraKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BingeTrackScope {
    /// Verified `daily` record matched `month.days` time.
    ThatDay,
    /// Day pruned from `daily`, showing that month's top song cleanly labelled.
    ThatMonth,
    None,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BingeDay {
    pub date: time::Date,
    pub minutes: u64,
    /// `Some` only when `daily` holds verified whole-day detail.
    pub plays: Option<u32>,
    pub top_track: Option<RankedSong>,
    pub track_scope: BingeTrackScope,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Daypart {
    /// Midnight to 06:00.
    LateNight,
    /// 06:00 to 12:00.
    Morning,
    /// 12:00 to 18:00.
    Afternoon,
    /// 18:00 to midnight.
    Evening,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DaypartShare {
    pub late_night: f64,
    pub morning: f64,
    pub afternoon: f64,
    pub evening: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ListeningRhythm {
    /// Length 24, normalised 0..=1 from raw hourly time.
    pub normalised_hours: [f64; 24],
    /// 0..24, taking the earliest hour on a tie.
    pub peak_hour: u8,
    pub dominant_daypart: Daypart,
    pub daypart_shares: DaypartShare,
    /// Share of listening across 22:00..04:00 for Night Owl scoring.
    pub(crate) late_night_persona_share: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConsistencyStats {
    pub active_days: u32,
    /// Days elapsed in the year so far, or the full year once over.
    pub elapsed_days: u32,
    pub longest_streak: u32,
    /// Monday = 0 .. Sunday = 6.
    pub best_weekday: u8,
    /// One normalised intensity per Monday-first calendar week (0.0..=1.0).
    pub weekly_intensity: Vec<f64>,
    /// Inclusive week range covered by the longest streak; `None` when under 2 days.
    pub streak_week_range: Option<RangeInclusive<usize>>,
}

/// Ordered in strict tie-break priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum PersonaKind {
    NightOwl = 0,
    EarlyBird = 1,
    ObsessiveLooper = 2,
    StreakKeeper = 3,
    DeepDiver = 4,
    AlbumDevotee = 5,
    MarathonListener = 6,
    Explorer = 7,
    Loyalist = 8,
}

/// Typed metrics so the UI localises every proof line cleanly across languages.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PersonaEvidence {
    LateNightShare {
        percent: u32,
        peak_hour: u8,
    },
    MorningShare {
        percent: u32,
        peak_hour: u8,
    },
    TopSongReplay {
        title: String,
        plays: u32,
        share_percent: u32,
    },
    LongestStreak {
        days: u32,
        active_days: u32,
    },
    ArtistDepth {
        artist: String,
        songs: usize,
        plays: u32,
    },
    TopAlbumShare {
        album: String,
        plays: u32,
        share_percent: u32,
    },
    DailyAverage {
        minutes_per_active_day: u64,
        binge_minutes: u64,
    },
    Variety {
        unique_songs: usize,
        unique_artists: usize,
    },
    TopArtistDominance {
        artist: String,
        share_percent: u32,
        era_months: usize,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct PersonaTrait {
    pub kind: PersonaKind,
    pub score: f64,
    pub evidence: PersonaEvidence,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ListeningPersona {
    pub primary: PersonaTrait,
    /// Up to two non-conflicting secondary traits scoring at least 0.25.
    pub secondary: Vec<PersonaTrait>,
}

/// Precomputed analytics for one year's Replay story so the UI performs zero aggregation.
#[derive(Debug, Clone, PartialEq)]
pub struct ReplayYearStory {
    pub year: i32,
    pub total_minutes: u64,
    pub rounded_hours: u64,
    pub total_days: f64,
    pub total_plays: u64,
    pub unique_songs: usize,
    pub unique_artists: usize,
    pub year_over_year: Option<YearOverYear>,
    pub collage_thumbnails: Vec<String>,
    pub finale_thumbnails: Vec<String>,
    pub soundtrack_tracks: Vec<Track>,
    pub opening_track: Option<OpeningTrack>,
    /// Always twelve entries, January to December.
    pub months: [MonthArc; 12],
    pub busiest_month_index: Option<usize>,
    /// Up to four non-overlapping contiguous active-month chapters.
    pub eras: Vec<ListeningEra>,
    pub top_songs: Vec<RankedSong>,
    pub top_artists: Vec<RankedArtist>,
    pub top_albums: Vec<RankedAlbum>,
    /// `None`, like `consistency` and `rhythm`, when any month lacks full day detail.
    pub biggest_day: Option<BingeDay>,
    pub consistency: Option<ConsistencyStats>,
    pub rhythm: Option<ListeningRhythm>,
    pub persona: Option<ListeningPersona>,
    pub available_slides: Vec<ReplayStorySlide>,
}

impl ReplayYearStory {
    /// Patches artist portraits in place without rebuilding the story; returns whether any changed.
    pub fn applying_artist_thumbnails(&mut self, map: &HashMap<String, String>) -> bool {
        let mut changed = false;
        for artist in &mut self.top_artists {
            if let Some(channel_id) = artist.channel_id.as_deref()
                && let Some(url) = map.get(channel_id)
                && artist.thumbnail.as_deref() != Some(url.as_str())
            {
                artist.thumbnail = Some(url.clone());
                changed = true;
            }
        }
        changed
    }
}

const COMMON_MONTH_COUNTS: [usize; 12] = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
const LEAP_MONTH_COUNTS: [usize; 12] = [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
const COMMON_MONTH_OFFSETS: [usize; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
const LEAP_MONTH_OFFSETS: [usize; 12] = [0, 31, 60, 91, 121, 152, 182, 213, 244, 274, 305, 335];
/// 22:00 through 03:59, the Night Owl scoring window.
const NIGHT_OWL_HOURS: [usize; 6] = [22, 23, 0, 1, 2, 3];

struct YearGrid {
    year: i32,
    jan1: time::Date,
    next_jan1: time::Date,
    jan1_jd: i32,
    days_in_year: usize,
    /// Monday = 0 .. Sunday = 6.
    jan1_weekday_offset: usize,
    week_count: usize,
    month_offsets: &'static [usize; 12],
    month_counts: &'static [usize; 12],
}

impl YearGrid {
    fn new(year: i32) -> Option<Self> {
        let jan1 = time::Date::from_calendar_date(year, time::Month::January, 1).ok()?;
        let next_jan1 =
            time::Date::from_calendar_date(year.checked_add(1)?, time::Month::January, 1).ok()?;
        let is_leap = time::util::is_leap_year(year);
        let days_in_year = if is_leap { 366 } else { 365 };
        let jan1_weekday_offset = usize::from(jan1.weekday().number_days_from_monday());
        let week_count = (jan1_weekday_offset + days_in_year).div_ceil(7);
        Some(Self {
            year,
            jan1,
            next_jan1,
            jan1_jd: jan1.to_julian_day(),
            days_in_year,
            jan1_weekday_offset,
            week_count,
            month_offsets: if is_leap {
                &LEAP_MONTH_OFFSETS
            } else {
                &COMMON_MONTH_OFFSETS
            },
            month_counts: if is_leap {
                &LEAP_MONTH_COUNTS
            } else {
                &COMMON_MONTH_COUNTS
            },
        })
    }

    fn resolve_day(&self, doy: usize) -> Option<(u8, time::Date)> {
        let ordinal = u16::try_from(doy + 1).ok()?;
        let date = time::Date::from_ordinal_date(self.year, ordinal).ok()?;
        Some((u8::from(date.month()), date))
    }

    /// Elapsed days up to `today` when inspecting the current year so mid-year listeners aren't penalised.
    fn elapsed_days(&self, today: time::Date) -> u32 {
        if today >= self.next_jan1 || today < self.jan1 {
            return self.days_in_year as u32;
        }
        let elapsed = (today.to_julian_day() - self.jan1_jd) + 1;
        elapsed.clamp(1, self.days_in_year as i32) as u32
    }
}

struct DayScan {
    active_days: u32,
    earliest_active_day: Option<usize>,
    biggest_day: Option<usize>,
    biggest_day_ms: u64,
    longest_streak: u32,
    longest_streak_start_day: Option<usize>,
}

fn scan_days(day_ms: &[u64]) -> DayScan {
    let mut active_days = 0u32;
    let mut earliest_active_day = None;
    let mut biggest_day = None;
    let mut biggest_day_ms = 0u64;
    let mut longest_streak = 0u32;
    let mut longest_streak_start_day = None;
    let mut current_streak = 0u32;
    let mut current_streak_start = 0usize;

    for (doy, &ms) in day_ms.iter().enumerate() {
        if ms > 0 {
            active_days += 1;
            if earliest_active_day.is_none() {
                earliest_active_day = Some(doy);
            }
            if ms > biggest_day_ms {
                biggest_day_ms = ms;
                biggest_day = Some(doy);
            }
            current_streak += 1;
            if current_streak == 1 {
                current_streak_start = doy;
            }
            if current_streak > longest_streak {
                longest_streak = current_streak;
                longest_streak_start_day = Some(current_streak_start);
            }
        } else {
            current_streak = 0;
        }
    }

    DayScan {
        active_days,
        earliest_active_day,
        biggest_day,
        biggest_day_ms,
        longest_streak,
        longest_streak_start_day,
    }
}

struct MonthArtist<'a> {
    name: &'a str,
    tally: Tally,
    best_song: SongRank<'a>,
}

impl<'a> MonthArtist<'a> {
    fn add(&mut self, rank: SongRank<'a>, name: &'a str) {
        self.tally.add(rank.tally);
        if rank.beats(self.best_song) {
            self.name = name;
            self.best_song = rank;
        }
    }
}

struct ArtistAccumulator<'a> {
    key: String,
    channel_id: Option<&'a str>,
    name: &'a str,
    tally: Tally,
    unique_songs: usize,
    thumbnail: Option<&'a str>,
    best_song: SongRank<'a>,
    best_channel_song: Option<SongRank<'a>>,
    best_art_song: Option<SongRank<'a>>,
}

impl<'a> ArtistAccumulator<'a> {
    fn add(
        &mut self,
        rank: SongRank<'a>,
        name: &'a str,
        channel_id: Option<&'a str>,
        thumbnail: Option<&'a str>,
    ) {
        self.tally.add(rank.tally);
        self.unique_songs += 1;
        if let Some(cid) = channel_id
            && self.best_channel_song.is_none_or(|best| rank.beats(best))
        {
            self.channel_id = Some(cid);
            self.best_channel_song = Some(rank);
        }
        if rank.beats(self.best_song) {
            self.name = name;
            self.best_song = rank;
        }
        if let Some(thumb) = thumbnail
            && self.best_art_song.is_none_or(|best| rank.beats(best))
        {
            self.thumbnail = Some(thumb);
            self.best_art_song = Some(rank);
        }
    }
}

struct AlbumAccumulator<'a> {
    id: &'a str,
    name: &'a str,
    artist_name: &'a str,
    tally: Tally,
    unique_songs: usize,
    thumbnail: Option<&'a str>,
    best_song: SongRank<'a>,
    best_artist_song: Option<SongRank<'a>>,
    best_art_song: Option<SongRank<'a>>,
}

impl<'a> AlbumAccumulator<'a> {
    fn add(
        &mut self,
        rank: SongRank<'a>,
        name: &'a str,
        artist_name: &'a str,
        thumbnail: Option<&'a str>,
    ) {
        self.tally.add(rank.tally);
        self.unique_songs += 1;
        if rank.beats(self.best_song) {
            self.name = name;
            self.best_song = rank;
        }
        if !artist_name.is_empty() && self.best_artist_song.is_none_or(|best| rank.beats(best)) {
            self.artist_name = artist_name;
            self.best_artist_song = Some(rank);
        }
        if let Some(thumb) = thumbnail
            && self.best_art_song.is_none_or(|best| rank.beats(best))
        {
            self.thumbnail = Some(thumb);
            self.best_art_song = Some(rank);
        }
    }
}

fn make_ranked_song(track: &Track, tally: Tally) -> RankedSong {
    RankedSong {
        track: track.clone(),
        plays: tally.plays,
        minutes: minutes(tally.ms),
        thumbnail: track
            .thumb
            .as_deref()
            .map(|url| api::resize_thumb(url, api::CARD_THUMB)),
    }
}

fn song_beats(cand: (&Track, Tally), cur: (&Track, Tally)) -> bool {
    match cand.1.cmp(&cur.1) {
        Ordering::Greater => true,
        Ordering::Less => false,
        Ordering::Equal => (&cand.0.title, &cand.0.id) < (&cur.0.title, &cur.0.id),
    }
}

fn build_collage_thumbnails<'a>(
    top_songs: &[(&'a Track, Tally)],
    albums: impl Iterator<Item = &'a AlbumAccumulator<'a>>,
) -> Vec<String> {
    let mut result = Vec::with_capacity(16);
    let mut seen: HashSet<String> = HashSet::with_capacity(16);

    for (track, _) in top_songs {
        if result.len() >= 16 {
            return result;
        }
        if let Some(url) = track.thumb.as_deref() {
            let key = api::canonical_key(url);
            if seen.insert(key) {
                result.push(api::resize_thumb(url, api::CARD_THUMB));
            }
        }
    }

    // Only rank album covers when top songs did not fill all 16 slots.
    let album_candidates: Vec<(&AlbumAccumulator<'a>, Tally)> = albums
        .filter(|a| a.thumbnail.is_some())
        .map(|a| (a, a.tally))
        .collect();
    for (album, _) in ranked(album_candidates, 32, |a| (a.name, a.id)) {
        if result.len() >= 16 {
            break;
        }
        if let Some(url) = album.thumbnail {
            let key = api::canonical_key(url);
            if seen.insert(key) {
                result.push(api::resize_thumb(url, api::CARD_THUMB));
            }
        }
    }
    result
}

fn build_finale_thumbnails(
    top_songs: &[RankedSong],
    top_albums: &[RankedAlbum],
    collage: &[String],
) -> Vec<String> {
    let mut result = Vec::with_capacity(5);
    let mut seen: HashSet<String> = HashSet::with_capacity(5);
    let urls = top_songs
        .iter()
        .filter_map(|s| s.thumbnail.as_deref())
        .chain(top_albums.iter().filter_map(|a| a.thumbnail.as_deref()))
        .chain(collage.iter().map(String::as_str));
    for url in urls {
        if result.len() >= 5 {
            break;
        }
        if seen.insert(api::canonical_key(url)) {
            result.push(url.to_owned());
        }
    }
    result
}

fn build_soundtrack_tracks(
    top_songs: &[RankedSong],
    opening: Option<&OpeningTrack>,
    biggest_day: Option<&BingeDay>,
) -> Vec<Track> {
    if !top_songs.is_empty() {
        return top_songs.iter().take(5).map(|s| s.track.clone()).collect();
    }
    let mut out: Vec<Track> = Vec::with_capacity(2);
    for track in [
        opening.map(|o| &o.track),
        biggest_day
            .and_then(|b| b.top_track.as_ref())
            .map(|s| &s.track),
    ]
    .into_iter()
    .flatten()
    {
        if out.first().is_none_or(|t| t.id != track.id) {
            out.push(track.clone());
        }
    }
    out
}

fn build_consistency(
    scan: &DayScan,
    day_ms: &[u64],
    weekday_ms: &[u64; 7],
    grid: &YearGrid,
    elapsed_days: u32,
) -> Option<ConsistencyStats> {
    if scan.active_days == 0 {
        return None;
    }
    let mut best_weekday = 0u8;
    let mut best_weekday_ms = 0u64;
    let mut any_weekday = false;
    for (idx, &ms) in weekday_ms.iter().enumerate() {
        if !any_weekday || ms > best_weekday_ms {
            any_weekday = true;
            best_weekday_ms = ms;
            best_weekday = idx as u8;
        }
    }

    let mut weekly_ms = vec![0u64; grid.week_count];
    let mut max_week_ms = 0u64;
    for (doy, &ms) in day_ms.iter().enumerate() {
        if ms == 0 {
            continue;
        }
        let week = (grid.jan1_weekday_offset + doy) / 7;
        if let Some(slot) = weekly_ms.get_mut(week) {
            *slot = slot.saturating_add(ms);
            if *slot > max_week_ms {
                max_week_ms = *slot;
            }
        }
    }
    let weekly_intensity = weekly_ms
        .into_iter()
        .map(|ms| {
            if max_week_ms > 0 {
                ms as f64 / max_week_ms as f64
            } else {
                0.0
            }
        })
        .collect();

    let streak_week_range = if scan.longest_streak >= 2
        && let Some(start_day) = scan.longest_streak_start_day
        && grid.week_count > 0
    {
        let start_week = ((grid.jan1_weekday_offset + start_day) / 7).min(grid.week_count - 1);
        let end_day = start_day + scan.longest_streak as usize - 1;
        let end_week = ((grid.jan1_weekday_offset + end_day) / 7).min(grid.week_count - 1);
        Some(start_week..=start_week.max(end_week))
    } else {
        None
    };

    Some(ConsistencyStats {
        active_days: scan.active_days,
        // A time zone or clock shift can log a play past today, so never exceed active days.
        elapsed_days: elapsed_days.max(scan.active_days),
        longest_streak: scan.longest_streak,
        best_weekday,
        weekly_intensity,
        streak_week_range,
    })
}

struct EraRun {
    start_month: u8,
    end_month: u8,
    minutes: u64,
    artist_key: Option<String>,
    artist_name: Option<String>,
}

impl EraRun {
    fn month_count(&self) -> u64 {
        u64::from(self.end_month - self.start_month) + 1
    }

    fn is_anchored_artist(&self) -> bool {
        self.artist_key.is_some() && self.month_count() >= 2
    }
}

fn merged_run(first: &EraRun, second: &EraRun) -> EraRun {
    EraRun {
        start_month: first.start_month,
        end_month: second.end_month,
        minutes: first.minutes.saturating_add(second.minutes),
        artist_key: None,
        artist_name: None,
    }
}

fn classify_era_phase(run: &EraRun, busiest_month_index: Option<usize>, median: f64) -> EraPhase {
    if let Some(peak) = busiest_month_index {
        let peak_month = (peak + 1) as u8;
        if (run.start_month..=run.end_month).contains(&peak_month) {
            return EraPhase::PeakSeason;
        }
    }
    let average = run.minutes as f64 / run.month_count().max(1) as f64;
    if median > 0.0 && average >= 1.25 * median {
        return EraPhase::HeavyRotation;
    }
    if median > 0.0 && average <= 0.70 * median {
        return EraPhase::ChillPhase;
    }
    EraPhase::Exploration
}

fn build_eras(
    month_arcs: &[MonthArc; 12],
    busiest_month_index: Option<usize>,
) -> Vec<ListeningEra> {
    let mut runs: Vec<EraRun> = Vec::with_capacity(12);
    let mut active_minutes: Vec<u64> = Vec::with_capacity(12);

    // Silent months are never covered and always break contiguity.
    for arc in month_arcs {
        if arc.minutes == 0 {
            continue;
        }
        active_minutes.push(arc.minutes);
        if let Some(last) = runs.last_mut()
            && last.end_month + 1 == arc.month
            && last.artist_key == arc.dominant_artist_key
        {
            last.end_month = arc.month;
            last.minutes = last.minutes.saturating_add(arc.minutes);
        } else {
            runs.push(EraRun {
                start_month: arc.month,
                end_month: arc.month,
                minutes: arc.minutes,
                artist_key: arc.dominant_artist_key.clone(),
                artist_name: arc.dominant_artist.clone(),
            });
        }
    }

    if runs.is_empty() {
        return Vec::new();
    }

    active_minutes.sort_unstable();
    let median = if active_minutes.len().is_multiple_of(2) {
        let mid = active_minutes.len() / 2;
        (active_minutes[mid - 1] as f64 + active_minutes[mid] as f64) / 2.0
    } else {
        active_minutes[active_minutes.len() / 2] as f64
    };

    if runs.len() > 4 {
        // Keep multi-month artist runs anchored while coalescing contiguous 1-month runs into phases.
        let mut coalesced: Vec<EraRun> = Vec::with_capacity(runs.len());
        for run in runs {
            if let Some(last) = coalesced.last_mut()
                && last.end_month + 1 == run.start_month
                && !last.is_anchored_artist()
                && !run.is_anchored_artist()
            {
                *last = merged_run(last, &run);
            } else {
                coalesced.push(run);
            }
        }
        runs = coalesced;
    }

    while runs.len() > 4 {
        // Merge the lowest-minutes contiguous pair so silent months stay untouched.
        let mut best_pair = None;
        let mut best_minutes = u64::MAX;
        for i in 0..runs.len() - 1 {
            if runs[i].end_month + 1 == runs[i + 1].start_month {
                let combined = runs[i].minutes.saturating_add(runs[i + 1].minutes);
                if combined < best_minutes {
                    best_minutes = combined;
                    best_pair = Some(i);
                }
            }
        }
        if let Some(idx) = best_pair {
            let combined = merged_run(&runs[idx], &runs[idx + 1]);
            runs.splice(idx..=idx + 1, std::iter::once(combined));
        } else {
            // Five or more isolated islands: keep the four strongest in chronological order.
            runs.sort_unstable_by(|a, b| {
                b.minutes
                    .cmp(&a.minutes)
                    .then_with(|| a.start_month.cmp(&b.start_month))
            });
            runs.truncate(4);
            runs.sort_unstable_by_key(|r| r.start_month);
            break;
        }
    }

    runs.into_iter()
        .enumerate()
        .map(|(id, run)| {
            let kind = match (run.artist_name.as_ref(), run.artist_key.as_ref()) {
                (Some(name), Some(_)) => EraKind::Artist(name.clone()),
                _ => EraKind::Phase(classify_era_phase(&run, busiest_month_index, median)),
            };
            ListeningEra {
                id,
                start_month: run.start_month,
                end_month: run.end_month,
                kind,
            }
        })
        .collect()
}

fn peak_hour(hours: &[usize], hour_ms: &[u64; 24]) -> u8 {
    let mut best_hour = hours.first().copied().unwrap_or(0);
    let mut best_ms = 0u64;
    let mut seen = false;
    for &hour in hours {
        let ms = hour_ms[hour];
        if !seen || ms > best_ms {
            seen = true;
            best_ms = ms;
            best_hour = hour;
        }
    }
    best_hour as u8
}

/// Shares come from hour buckets alone so months before hours were tracked do not dilute them.
fn build_rhythm(hour_ms: &[u64; 24]) -> Option<ListeningRhythm> {
    let total_ms = hour_ms.iter().copied().fold(0u64, u64::saturating_add);
    if total_ms == 0 {
        return None;
    }
    let max_ms = hour_ms.iter().copied().max().unwrap_or(1).max(1);
    let mut normalised_hours = [0.0f64; 24];
    for (dst, &ms) in normalised_hours.iter_mut().zip(hour_ms) {
        *dst = ms as f64 / max_ms as f64;
    }

    let late_night_ms: u64 = hour_ms[0..6].iter().copied().fold(0, u64::saturating_add);
    let morning_ms: u64 = hour_ms[6..12].iter().copied().fold(0, u64::saturating_add);
    let afternoon_ms: u64 = hour_ms[12..18].iter().copied().fold(0, u64::saturating_add);
    let evening_ms: u64 = hour_ms[18..24].iter().copied().fold(0, u64::saturating_add);
    let total = total_ms as f64;

    let daypart_shares = DaypartShare {
        late_night: late_night_ms as f64 / total,
        morning: morning_ms as f64 / total,
        afternoon: afternoon_ms as f64 / total,
        evening: evening_ms as f64 / total,
    };

    let dayparts = [
        (Daypart::LateNight, late_night_ms),
        (Daypart::Morning, morning_ms),
        (Daypart::Afternoon, afternoon_ms),
        (Daypart::Evening, evening_ms),
    ];
    let mut dominant_daypart = Daypart::LateNight;
    let mut best_daypart_ms = 0u64;
    let mut any = false;
    for (part, ms) in dayparts {
        if !any || ms > best_daypart_ms {
            any = true;
            best_daypart_ms = ms;
            dominant_daypart = part;
        }
    }

    let night_owl_ms: u64 = NIGHT_OWL_HOURS
        .iter()
        .map(|&h| hour_ms[h])
        .fold(0, u64::saturating_add);
    let all_hours: [usize; 24] = std::array::from_fn(|i| i);

    Some(ListeningRhythm {
        normalised_hours,
        peak_hour: peak_hour(&all_hours, hour_ms),
        dominant_daypart,
        daypart_shares,
        late_night_persona_share: night_owl_ms as f64 / total,
    })
}

fn ramp(value: f64, low: f64, high: f64) -> f64 {
    if high <= low {
        if value >= high { 1.0 } else { 0.0 }
    } else {
        ((value - low) / (high - low)).clamp(0.0, 1.0)
    }
}

/// Whole percent, never zero so a trait's proof line never reads 0%.
fn percent(share: f64) -> u32 {
    ((share * 100.0).round() as u32).max(1)
}

fn personas_conflict(a: PersonaKind, b: PersonaKind) -> bool {
    matches!(
        (a, b),
        (PersonaKind::NightOwl, PersonaKind::EarlyBird)
            | (PersonaKind::EarlyBird, PersonaKind::NightOwl)
            | (PersonaKind::Explorer, PersonaKind::ObsessiveLooper)
            | (PersonaKind::ObsessiveLooper, PersonaKind::Explorer)
            | (PersonaKind::Explorer, PersonaKind::Loyalist)
            | (PersonaKind::Loyalist, PersonaKind::Explorer)
    )
}

struct PersonaInput<'a> {
    total_plays: u64,
    total_minutes: u64,
    unique_songs: usize,
    unique_artists: usize,
    top_songs: &'a [RankedSong],
    top_artists: &'a [RankedArtist],
    top_albums: &'a [RankedAlbum],
    artist_accumulators: &'a HashMap<String, ArtistAccumulator<'a>>,
    month_arcs: &'a [MonthArc; 12],
    active_months_count: usize,
    biggest_day: Option<&'a BingeDay>,
    consistency: Option<&'a ConsistencyStats>,
    rhythm: Option<&'a ListeningRhythm>,
    hour_ms: &'a [u64; 24],
}

fn deepest_artist<'a>(
    accumulators: &'a HashMap<String, ArtistAccumulator<'a>>,
) -> Option<&'a ArtistAccumulator<'a>> {
    let mut best: Option<&ArtistAccumulator<'a>> = None;
    for acc in accumulators.values() {
        if let Some(cur) = best {
            let beats = match acc.unique_songs.cmp(&cur.unique_songs) {
                Ordering::Greater => true,
                Ordering::Less => false,
                Ordering::Equal => match acc.tally.cmp(&cur.tally) {
                    Ordering::Greater => true,
                    Ordering::Less => false,
                    Ordering::Equal => acc.name < cur.name,
                },
            };
            if !beats {
                continue;
            }
        }
        best = Some(acc);
    }
    best
}

fn build_persona(input: &PersonaInput<'_>) -> Option<ListeningPersona> {
    // Honesty floor: avoid labelling a listener from a handful of stray plays.
    if input.total_plays < 5 && input.total_minutes < 10 {
        return None;
    }

    let mut candidates: Vec<PersonaTrait> = Vec::with_capacity(9);

    if let Some(rhythm) = input.rhythm {
        if rhythm.late_night_persona_share >= 0.25 {
            let score = ramp(rhythm.late_night_persona_share, 0.22, 0.58);
            candidates.push(PersonaTrait {
                kind: PersonaKind::NightOwl,
                score,
                evidence: PersonaEvidence::LateNightShare {
                    percent: percent(rhythm.late_night_persona_share),
                    peak_hour: peak_hour(&NIGHT_OWL_HOURS, input.hour_ms),
                },
            });
        }
        if rhythm.daypart_shares.morning >= 0.25 {
            let score = ramp(rhythm.daypart_shares.morning, 0.22, 0.58);
            candidates.push(PersonaTrait {
                kind: PersonaKind::EarlyBird,
                score,
                evidence: PersonaEvidence::MorningShare {
                    percent: percent(rhythm.daypart_shares.morning),
                    peak_hour: peak_hour(&[6, 7, 8, 9, 10, 11], input.hour_ms),
                },
            });
        }
    }

    if let Some(top_song) = input.top_songs.first()
        && input.total_plays > 0
        && top_song.plays >= 3
    {
        let share = (f64::from(top_song.plays) / input.total_plays as f64).min(1.0);
        if share >= 0.12 || top_song.plays >= 10 {
            let score =
                0.65 * ramp(share, 0.05, 0.28) + 0.35 * ramp(f64::from(top_song.plays), 3.0, 60.0);
            if score > 0.0 {
                candidates.push(PersonaTrait {
                    kind: PersonaKind::ObsessiveLooper,
                    score,
                    evidence: PersonaEvidence::TopSongReplay {
                        title: top_song.track.title.clone(),
                        plays: top_song.plays,
                        share_percent: percent(share),
                    },
                });
            }
        }
    }

    if let Some(consistency) = input.consistency
        && consistency.longest_streak >= 3
    {
        let active_ratio =
            f64::from(consistency.active_days) / f64::from(consistency.elapsed_days.max(1));
        let score = 0.60 * ramp(f64::from(consistency.longest_streak), 2.0, 30.0)
            + 0.40 * ramp(active_ratio, 0.15, 0.80);
        if score > 0.0 {
            candidates.push(PersonaTrait {
                kind: PersonaKind::StreakKeeper,
                score,
                evidence: PersonaEvidence::LongestStreak {
                    days: consistency.longest_streak,
                    active_days: consistency.active_days,
                },
            });
        }
    }

    if let Some(deepest) = deepest_artist(input.artist_accumulators)
        && deepest.unique_songs >= 5
        && deepest.tally.plays >= 10
    {
        let score = 0.70 * ramp(deepest.unique_songs as f64, 4.0, 28.0)
            + 0.30 * ramp(f64::from(deepest.tally.plays), 10.0, 120.0);
        if score > 0.0 {
            candidates.push(PersonaTrait {
                kind: PersonaKind::DeepDiver,
                score,
                evidence: PersonaEvidence::ArtistDepth {
                    artist: deepest.name.to_owned(),
                    songs: deepest.unique_songs,
                    plays: deepest.tally.plays,
                },
            });
        }
    }

    if let Some(top_album) = input.top_albums.first()
        && top_album.plays >= 5
        && top_album.unique_songs >= 3
        && input.total_plays > 0
    {
        let share = (f64::from(top_album.plays) / input.total_plays as f64).min(1.0);
        let score =
            0.65 * ramp(share, 0.08, 0.40) + 0.35 * ramp(top_album.unique_songs as f64, 2.0, 12.0);
        if score > 0.0 {
            candidates.push(PersonaTrait {
                kind: PersonaKind::AlbumDevotee,
                score,
                evidence: PersonaEvidence::TopAlbumShare {
                    album: top_album.name.clone(),
                    plays: top_album.plays,
                    share_percent: percent(share),
                },
            });
        }
    }

    // Both are `None` unless every month has full day detail, so minutes match active days.
    if let (Some(consistency), Some(binge)) = (input.consistency, input.biggest_day)
        && consistency.active_days >= 1
    {
        let daily_average =
            (input.total_minutes as f64 / f64::from(consistency.active_days)).round() as u64;
        if daily_average >= 45 || binge.minutes >= 180 {
            let score = 0.60 * ramp(daily_average as f64, 30.0, 150.0)
                + 0.40 * ramp(binge.minutes as f64, 120.0, 480.0);
            if score > 0.0 {
                candidates.push(PersonaTrait {
                    kind: PersonaKind::MarathonListener,
                    score,
                    evidence: PersonaEvidence::DailyAverage {
                        minutes_per_active_day: daily_average,
                        binge_minutes: binge.minutes,
                    },
                });
            }
        }
    }

    if input.unique_songs >= 5 && input.total_plays > 0 {
        let novelty_ratio = input.unique_songs as f64 / input.total_plays as f64;
        let song_breadth = ramp(input.unique_songs as f64, 4.0, 100.0);
        let artist_breadth = if input.unique_artists > 0 {
            ramp(input.unique_artists as f64, 2.0, 40.0)
        } else {
            0.0
        };
        // Gated on novelty, as a large library played on repeat is breadth without exploring.
        let score =
            ramp(novelty_ratio, 0.25, 0.85) * (0.50 + 0.25 * song_breadth + 0.25 * artist_breadth);
        if score > 0.0 {
            candidates.push(PersonaTrait {
                kind: PersonaKind::Explorer,
                score,
                evidence: PersonaEvidence::Variety {
                    unique_songs: input.unique_songs,
                    unique_artists: input.unique_artists,
                },
            });
        }
    }

    if let Some(top_artist) = input.top_artists.first()
        && input.total_plays > 0
    {
        let share = (f64::from(top_artist.plays) / input.total_plays as f64).min(1.0);
        let era_months = input
            .month_arcs
            .iter()
            .filter(|m| m.dominant_artist_key.as_deref() == Some(top_artist.id.as_str()))
            .count();
        if share >= 0.15 || era_months >= 2 {
            let month_ratio = era_months as f64 / input.active_months_count.max(1) as f64;
            let score = 0.65 * ramp(share, 0.12, 0.55) + 0.35 * ramp(month_ratio, 0.20, 0.80);
            if score > 0.0 {
                candidates.push(PersonaTrait {
                    kind: PersonaKind::Loyalist,
                    score,
                    evidence: PersonaEvidence::TopArtistDominance {
                        artist: top_artist.name.clone(),
                        share_percent: percent(share),
                        era_months,
                    },
                });
            }
        }
    }

    // Sparse legacy years above the floor still receive an honest trait when songs exist.
    if candidates.is_empty() && input.unique_songs > 0 {
        let novelty = if input.total_plays > 0 {
            input.unique_songs as f64 / input.total_plays as f64
        } else {
            0.5
        };
        candidates.push(PersonaTrait {
            kind: PersonaKind::Explorer,
            score: novelty.clamp(0.1, 1.0),
            evidence: PersonaEvidence::Variety {
                unique_songs: input.unique_songs,
                unique_artists: input.unique_artists,
            },
        });
    }

    if candidates.is_empty() {
        return None;
    }

    candidates.sort_unstable_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.kind.cmp(&b.kind))
    });

    let mut iter = candidates.into_iter();
    let primary = iter.next()?;
    let mut secondary = Vec::with_capacity(2);
    for cand in iter {
        if cand.score < 0.25 {
            break;
        }
        if personas_conflict(primary.kind, cand.kind)
            || secondary
                .iter()
                .any(|kept: &PersonaTrait| personas_conflict(kept.kind, cand.kind))
        {
            continue;
        }
        secondary.push(cand);
        if secondary.len() == 2 {
            break;
        }
    }

    Some(ListeningPersona { primary, secondary })
}

impl Replay {
    /// Builds a year's Replay story, or `None` when nothing was played or heard in `year`.
    /// Pass `precomputed_yoy` (`Some(delta)`) to reuse an already-calculated year-over-year delta.
    pub fn year_story(
        &self,
        year: i32,
        now: time::OffsetDateTime,
        precomputed_yoy: Option<Option<f64>>,
    ) -> Option<ReplayYearStory> {
        let mut year_month_indices = Vec::with_capacity(12);
        let mut estimated_songs = 0usize;
        for (idx, month) in self.months.iter().enumerate() {
            if month.month.year == year {
                year_month_indices.push(idx);
                estimated_songs += month.songs.len();
            }
        }
        if year_month_indices.is_empty() {
            return None;
        }
        let grid = YearGrid::new(year)?;

        let mut year_total = Tally::default();
        let mut year_songs: HashMap<&str, (&Track, Tally)> =
            HashMap::with_capacity(estimated_songs.min(self.tracks.len()));
        let mut hour_ms = [0u64; 24];
        let mut day_ms = vec![0u64; grid.days_in_year];
        let mut weekday_ms = [0u64; 7];
        let mut month_totals = [Tally::default(); 12];
        let mut month_top_tracks: [Option<RankedSong>; 12] = std::array::from_fn(|_| None);
        let mut month_dominant_artists: [Option<String>; 12] = std::array::from_fn(|_| None);
        let mut month_dominant_keys: [Option<String>; 12] = std::array::from_fn(|_| None);
        let mut whole_days = true;
        let mut month_has_days = [true; 12];
        let mut scratch = String::new();

        for idx in year_month_indices {
            let month = &self.months[idx];
            year_total.add(month.total);
            let month_day_sum = month
                .days
                .values()
                .fold(0u64, |acc, t| acc.saturating_add(t.ms));
            let has_days = month_day_sum >= month.total.ms;
            if !has_days {
                whole_days = false;
            }
            for (dst, src) in hour_ms.iter_mut().zip(&month.hours) {
                *dst = dst.saturating_add(src.ms);
            }

            let month_slot = usize::from(month.month.month).checked_sub(1);
            let Some(slot) = month_slot.filter(|&s| s < 12) else {
                for (id, &tally) in &month.songs {
                    if let Some((_, sum)) = year_songs.get_mut(id.as_str()) {
                        sum.add(tally);
                    } else if let Some(track) = self.tracks.get(id.as_str()) {
                        year_songs.insert(id.as_str(), (track, tally));
                    }
                }
                continue;
            };

            let start_offset = grid.month_offsets[slot];
            let max_days = grid.month_counts[slot];
            for (&day, tally) in &month.days {
                let day_idx = usize::from(day).wrapping_sub(1);
                if day_idx < max_days && tally.ms > 0 {
                    let doy = start_offset + day_idx;
                    if doy < grid.days_in_year {
                        day_ms[doy] = day_ms[doy].saturating_add(tally.ms);
                        let wd = (grid.jan1_weekday_offset + doy) % 7;
                        weekday_ms[wd] = weekday_ms[wd].saturating_add(tally.ms);
                    }
                }
            }

            month_totals[slot].add(month.total);
            month_has_days[slot] = has_days;

            let mut best_song: Option<(&Track, Tally)> = None;
            let mut month_artists: HashMap<String, MonthArtist<'_>> =
                HashMap::with_capacity(month.songs.len().min(64));

            for (id, &tally) in &month.songs {
                let track = if let Some((kept, sum)) = year_songs.get_mut(id.as_str()) {
                    sum.add(tally);
                    *kept
                } else {
                    let Some(found) = self.tracks.get(id.as_str()) else {
                        continue;
                    };
                    year_songs.insert(id.as_str(), (found, tally));
                    found
                };

                if best_song.is_none_or(|cur| song_beats((track, tally), cur)) {
                    best_song = Some((track, tally));
                }

                let song_rank = SongRank {
                    tally,
                    id: track.id.as_str(),
                };
                unique_song_artists(track, |name, _| {
                    lowercase_into(name, &mut scratch);
                    if let Some(entry) = month_artists.get_mut(scratch.as_str()) {
                        entry.add(song_rank, name);
                    } else {
                        month_artists.insert(
                            scratch.clone(),
                            MonthArtist {
                                name,
                                tally,
                                best_song: song_rank,
                            },
                        );
                    }
                });
            }

            let mut dominant_key: Option<&str> = None;
            let mut dominant: Option<&MonthArtist<'_>> = None;
            for (key, artist) in &month_artists {
                if let (Some(cur), Some(cur_key)) = (dominant, dominant_key)
                    && (artist.tally < cur.tally
                        || (artist.tally == cur.tally && key.as_str() >= cur_key))
                {
                    continue;
                }
                dominant_key = Some(key.as_str());
                dominant = Some(artist);
            }
            month_top_tracks[slot] = best_song.map(|(t, tally)| make_ranked_song(t, tally));
            month_dominant_artists[slot] = dominant.map(|a| a.name.to_owned());
            month_dominant_keys[slot] = dominant_key.map(str::to_owned);
        }

        if year_total.plays == 0 && year_total.ms == 0 {
            return None;
        }

        let mut busiest_month_index = None;
        let mut busiest_month_ms = 0u64;
        let mut busiest_month_plays = 0u32;
        let mut active_months_count = 0usize;

        let month_arcs: [MonthArc; 12] = std::array::from_fn(|i| {
            let total = month_totals[i];
            let mins = minutes(total.ms);
            if mins > 0 {
                active_months_count += 1;
            }
            if total.ms > 0 {
                let beats = total.ms > busiest_month_ms
                    || (total.ms == busiest_month_ms && total.plays > busiest_month_plays);
                if busiest_month_index.is_none() || beats {
                    busiest_month_index = Some(i);
                    busiest_month_ms = total.ms;
                    busiest_month_plays = total.plays;
                }
            }
            MonthArc {
                month: (i + 1) as u8,
                minutes: mins,
                plays: total.plays,
                top_track: month_top_tracks[i].take(),
                dominant_artist: month_dominant_artists[i].take(),
                dominant_artist_key: month_dominant_keys[i].take(),
            }
        });

        let mut artist_accumulators: HashMap<String, ArtistAccumulator<'_>> =
            HashMap::with_capacity(year_songs.len().min(512));
        let mut album_accumulators: HashMap<&str, AlbumAccumulator<'_>> =
            HashMap::with_capacity(year_songs.len().min(512));

        for (&id, &(track, tally)) in &year_songs {
            let song_rank = SongRank { tally, id };
            let thumb = track.thumb.as_deref();
            unique_song_artists(track, |name, channel_id| {
                lowercase_into(name, &mut scratch);
                if let Some(acc) = artist_accumulators.get_mut(scratch.as_str()) {
                    acc.add(song_rank, name, channel_id, thumb);
                } else {
                    artist_accumulators.insert(
                        scratch.clone(),
                        ArtistAccumulator {
                            key: scratch.clone(),
                            channel_id,
                            name,
                            tally,
                            unique_songs: 1,
                            thumbnail: thumb,
                            best_song: song_rank,
                            best_channel_song: channel_id.map(|_| song_rank),
                            best_art_song: thumb.map(|_| song_rank),
                        },
                    );
                }
            });

            if let Some(album_id) = track.album_id() {
                let album_name = track.album_name();
                let first_artist = track.artists.first().map_or("", |a| a.name.as_str());
                if let Some(acc) = album_accumulators.get_mut(album_id) {
                    acc.add(song_rank, album_name, first_artist, thumb);
                } else {
                    album_accumulators.insert(
                        album_id,
                        AlbumAccumulator {
                            id: album_id,
                            name: album_name,
                            artist_name: first_artist,
                            tally,
                            unique_songs: 1,
                            thumbnail: thumb,
                            best_song: song_rank,
                            best_artist_song: (!first_artist.is_empty()).then_some(song_rank),
                            best_art_song: thumb.map(|_| song_rank),
                        },
                    );
                }
            }
        }

        let unique_songs = year_songs.len();
        let unique_artists = artist_accumulators.len();

        let ranked_top_songs = ranked(year_songs.values().copied().collect(), 48, |t| {
            (&t.title, &t.id)
        });
        let top_songs: Vec<RankedSong> = ranked_top_songs
            .iter()
            .take(5)
            .map(|&(t, tally)| make_ranked_song(t, tally))
            .collect();

        let artist_items: Vec<(&ArtistAccumulator<'_>, Tally)> =
            artist_accumulators.values().map(|a| (a, a.tally)).collect();
        let top_artists: Vec<RankedArtist> = ranked(artist_items, 5, |a| (a.name, a.key.as_str()))
            .into_iter()
            .map(|(acc, tally)| RankedArtist {
                id: acc.key.clone(),
                channel_id: acc.channel_id.map(str::to_owned),
                name: acc.name.to_owned(),
                plays: tally.plays,
                minutes: minutes(tally.ms),
                thumbnail: acc
                    .channel_id
                    .and_then(|cid| self.artist_thumbnails.get(cid).cloned())
                    .or_else(|| {
                        acc.thumbnail
                            .map(|url| api::resize_thumb(url, api::CARD_THUMB))
                    }),
            })
            .collect();

        let album_items: Vec<(&AlbumAccumulator<'_>, Tally)> =
            album_accumulators.values().map(|a| (a, a.tally)).collect();
        let top_albums: Vec<RankedAlbum> = ranked(album_items, 5, |a| (a.name, a.id))
            .into_iter()
            .map(|(acc, tally)| RankedAlbum {
                name: acc.name.to_owned(),
                artist_name: acc.artist_name.to_owned(),
                plays: tally.plays,
                minutes: minutes(tally.ms),
                unique_songs: acc.unique_songs,
                thumbnail: acc
                    .thumbnail
                    .map(|url| api::resize_thumb(url, api::CARD_THUMB)),
            })
            .collect();

        let collage_thumbnails =
            build_collage_thumbnails(&ranked_top_songs, album_accumulators.values());
        let finale_thumbnails =
            build_finale_thumbnails(&top_songs, &top_albums, &collage_thumbnails);

        let day_scan = scan_days(&day_ms);
        let consistency = if whole_days {
            build_consistency(
                &day_scan,
                &day_ms,
                &weekday_ms,
                &grid,
                grid.elapsed_days(now.date()),
            )
        } else {
            None
        };
        let biggest_day = if whole_days {
            self.build_binge_day(&day_scan, &grid, &month_arcs)
        } else {
            None
        };

        // Without the first active month's days, the earliest kept day is not the first play.
        let first_month = month_totals.iter().position(|t| t.plays > 0 || t.ms > 0);
        let first_month_has_days = first_month.map_or(whole_days, |slot| month_has_days[slot]);
        let earliest_doy = if first_month_has_days {
            day_scan.earliest_active_day
        } else {
            None
        };
        let opening_track = self.build_opening_track(earliest_doy, &day_ms, &grid, &month_arcs);

        let eras = build_eras(&month_arcs, busiest_month_index);
        // Hours began alongside days, so a part-detailed year never presents a slice as the year.
        let rhythm = if whole_days {
            build_rhythm(&hour_ms)
        } else {
            None
        };
        let yoy_delta = match precomputed_yoy {
            Some(value) => value,
            None => self
                .period_times(crate::api::ReplayPeriod::Year(year), now)
                .change
                .map(|(delta, _)| delta),
        };
        let year_over_year = yoy_delta.map(|change| YearOverYear { change });

        let total_minutes = minutes(year_total.ms);
        let total_plays = u64::from(year_total.plays);

        let persona = build_persona(&PersonaInput {
            total_plays,
            total_minutes,
            unique_songs,
            unique_artists,
            top_songs: &top_songs,
            top_artists: &top_artists,
            top_albums: &top_albums,
            artist_accumulators: &artist_accumulators,
            month_arcs: &month_arcs,
            active_months_count,
            biggest_day: biggest_day.as_ref(),
            consistency: consistency.as_ref(),
            rhythm: rhythm.as_ref(),
            hour_ms: &hour_ms,
        });

        let soundtrack_tracks =
            build_soundtrack_tracks(&top_songs, opening_track.as_ref(), biggest_day.as_ref());

        let mut available_slides = Vec::with_capacity(12);
        available_slides.push(ReplayStorySlide::Cover);
        if total_minutes > 0 && total_plays > 0 {
            available_slides.push(ReplayStorySlide::Totals);
        }
        if opening_track.is_some() {
            available_slides.push(ReplayStorySlide::FirstPlay);
        }
        if !top_songs.is_empty() {
            available_slides.push(ReplayStorySlide::TopSongs);
        }
        if !top_artists.is_empty() {
            available_slides.push(ReplayStorySlide::TopArtists);
        }
        if !top_albums.is_empty() {
            available_slides.push(ReplayStorySlide::TopAlbums);
        }
        if busiest_month_index.is_some() {
            available_slides.push(ReplayStorySlide::MonthlyArc);
        }
        if biggest_day.is_some() && consistency.as_ref().is_some_and(|c| c.active_days >= 2) {
            available_slides.push(ReplayStorySlide::BiggestDay);
        }
        if rhythm.is_some() {
            available_slides.push(ReplayStorySlide::Rhythm);
        }
        if consistency.as_ref().is_some_and(|c| c.active_days >= 2) {
            available_slides.push(ReplayStorySlide::Consistency);
        }
        if persona.is_some() {
            available_slides.push(ReplayStorySlide::Persona);
        }
        available_slides.push(ReplayStorySlide::Finale);

        Some(ReplayYearStory {
            year,
            total_minutes,
            rounded_hours: (year_total.ms as f64 / 3_600_000.0).round() as u64,
            total_days: year_total.ms as f64 / 86_400_000.0,
            total_plays,
            unique_songs,
            unique_artists,
            year_over_year,
            collage_thumbnails,
            finale_thumbnails,
            soundtrack_tracks,
            opening_track,
            months: month_arcs,
            busiest_month_index,
            eras,
            top_songs,
            top_artists,
            top_albums,
            biggest_day,
            consistency,
            rhythm,
            persona,
            available_slides,
        })
    }

    fn best_track(&self, songs: &HashMap<String, Tally>) -> Option<RankedSong> {
        let mut best: Option<(&Track, Tally)> = None;
        for (id, &tally) in songs {
            let Some(track) = self.tracks.get(id.as_str()) else {
                continue;
            };
            if best.is_none_or(|cur| song_beats((track, tally), cur)) {
                best = Some((track, tally));
            }
        }
        best.map(|(t, tally)| make_ranked_song(t, tally))
    }

    /// Only vouches for `daily` when its recorded time matches `month.days` cleanly.
    fn day_detail<'a>(
        &'a self,
        doy: usize,
        ms: u64,
        month: u8,
        grid: &YearGrid,
        month_arcs: &'a [MonthArc; 12],
    ) -> (Option<&'a DayPlays>, Option<&'a RankedSong>) {
        let target_jd = grid.jan1_jd + doy as i32;
        let record = self
            .daily
            .iter()
            .find(|d| d.day == target_jd && d.total.ms == ms);
        let month_top = month_arcs
            .get(usize::from(month).wrapping_sub(1))
            .and_then(|arc| arc.top_track.as_ref());
        (record, month_top)
    }

    fn build_binge_day(
        &self,
        scan: &DayScan,
        grid: &YearGrid,
        month_arcs: &[MonthArc; 12],
    ) -> Option<BingeDay> {
        let doy = scan.biggest_day?;
        if scan.biggest_day_ms == 0 {
            return None;
        }
        let (month, date) = grid.resolve_day(doy)?;
        let mins = minutes(scan.biggest_day_ms);
        let (record, month_top) =
            self.day_detail(doy, scan.biggest_day_ms, month, grid, month_arcs);
        if let Some(record) = record {
            let top_track = self.best_track(&record.songs);
            let track_scope = if top_track.is_some() {
                BingeTrackScope::ThatDay
            } else {
                BingeTrackScope::None
            };
            return Some(BingeDay {
                date,
                minutes: mins,
                plays: Some(record.total.plays),
                top_track,
                track_scope,
            });
        }
        let top_track = month_top.cloned();
        let track_scope = if top_track.is_some() {
            BingeTrackScope::ThatMonth
        } else {
            BingeTrackScope::None
        };
        Some(BingeDay {
            date,
            minutes: mins,
            plays: None,
            top_track,
            track_scope,
        })
    }

    fn build_opening_track(
        &self,
        earliest_doy: Option<usize>,
        day_ms: &[u64],
        grid: &YearGrid,
        month_arcs: &[MonthArc; 12],
    ) -> Option<OpeningTrack> {
        if let Some(doy) = earliest_doy
            && let Some((month, date)) = grid.resolve_day(doy)
        {
            let (record, month_top) = self.day_detail(doy, day_ms[doy], month, grid, month_arcs);
            if let Some(record) = record
                && let Some(top) = self.best_track(&record.songs)
            {
                let precision = if record.songs.len() == 1 {
                    OpeningPrecision::ExactDaySingleTrack
                } else {
                    OpeningPrecision::ExactDayTopTrack
                };
                return Some(OpeningTrack {
                    track: top.track,
                    date: Some(date),
                    month,
                    thumbnail: top.thumbnail,
                    precision,
                });
            }
            if let Some(month_top) = month_top {
                return Some(OpeningTrack {
                    track: month_top.track.clone(),
                    date: Some(date),
                    month,
                    thumbnail: month_top.thumbnail.clone(),
                    precision: OpeningPrecision::FirstActiveDayMonthTop,
                });
            }
        }

        // No trustworthy first day or its month kept no songs, so fall back to the earliest active month.
        for arc in month_arcs {
            if (arc.minutes > 0 || arc.plays > 0)
                && let Some(top) = &arc.top_track
            {
                return Some(OpeningTrack {
                    track: top.track.clone(),
                    date: None,
                    month: arc.month,
                    thumbnail: top.thumbnail.clone(),
                    precision: OpeningPrecision::FirstActiveMonthTop,
                });
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::ArtistRef;
    use std::time::Duration;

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

    fn make_track(
        id: &str,
        title: Option<&str>,
        artists: &[(Option<&str>, &str)],
        album: Option<(&str, &str)>,
        thumb: Option<&str>,
    ) -> Track {
        Track {
            id: id.into(),
            title: title.map_or_else(|| format!("Song {id}"), str::to_owned),
            artists: artists
                .iter()
                .map(|&(aid, name)| ArtistRef {
                    id: aid.map(str::to_owned),
                    name: name.to_owned(),
                })
                .collect(),
            album: album.map(|(aid, name)| (aid.to_owned(), name.to_owned())),
            thumb: thumb.map(str::to_owned),
            ..Default::default()
        }
    }

    fn record_n(
        replay: &mut Replay,
        track: &Track,
        times: u32,
        secs: u64,
        at: time::OffsetDateTime,
    ) {
        for _ in 0..times {
            replay.record(track, Duration::from_secs(secs), at);
        }
    }

    #[test]
    fn resolve_day_maps_day_of_year_to_month_and_date() {
        let leap = YearGrid::new(2024).unwrap();
        let date = |m, d| time::Date::from_calendar_date(2024, m, d).unwrap();
        assert_eq!(
            leap.resolve_day(0),
            Some((1, date(time::Month::January, 1)))
        );
        assert_eq!(
            leap.resolve_day(59),
            Some((2, date(time::Month::February, 29)))
        );
        assert_eq!(
            leap.resolve_day(365),
            Some((12, date(time::Month::December, 31)))
        );
        assert_eq!(leap.resolve_day(366), None);
        assert_eq!(YearGrid::new(2026).unwrap().resolve_day(365), None);
    }

    #[test]
    fn empty_year_returns_none() {
        let mut replay = Replay::default();
        assert!(
            replay
                .year_story(2026, moment(2026, 12, 31, 12), None)
                .is_none()
        );
        let other = make_track("other", None, &[], None, None);
        record_n(&mut replay, &other, 3, 200, moment(2025, 6, 10, 12));
        assert!(
            replay
                .year_story(2026, moment(2026, 12, 31, 12), None)
                .is_none()
        );
    }

    #[test]
    fn full_active_year_builds_all_twelve_slides_and_insights() {
        let mut replay = Replay::default();
        let a_art1 = make_track(
            "a1",
            Some("Prism"),
            &[(Some("UCa"), "Aurora")],
            Some(("albA", "Northern")),
            Some("https://lh3.googleusercontent.com/artA1=w120-h120-l80-rj"),
        );
        let a_art2 = make_track(
            "a2",
            Some("Drift"),
            &[(Some("UCa"), "Aurora")],
            Some(("albA", "Northern")),
            Some("https://lh3.googleusercontent.com/artA2=w120-h120-l80-rj"),
        );
        let a_art3 = make_track(
            "a3",
            Some("Glass"),
            &[(Some("UCa"), "Aurora")],
            Some(("albA", "Northern")),
            Some("https://lh3.googleusercontent.com/artA3=w120-h120-l80-rj"),
        );
        let b_no_art = make_track(
            "b0",
            Some("Mist"),
            &[(Some("UCb"), "Boreal")],
            Some(("albB", "Solstice")),
            None,
        );
        let b1 = make_track(
            "b1",
            Some("Frost"),
            &[(Some("UCb"), "Boreal")],
            Some(("albB", "Solstice")),
            Some("https://lh3.googleusercontent.com/artB1=w120-h120-l80-rj"),
        );
        let c1 = make_track(
            "c1",
            Some("Harbour"),
            &[(None, "Cobalt")],
            Some(("albC", "Tides")),
            Some("https://lh3.googleusercontent.com/artC1=w120-h120-l80-rj"),
        );
        let d1 = make_track(
            "d1",
            Some("Lantern"),
            &[(Some("UCd"), "Dusk")],
            None,
            Some("https://lh3.googleusercontent.com/artD1=w120-h120-l80-rj"),
        );
        let e1 = make_track(
            "e1",
            Some("Signal"),
            &[(Some("UCe"), "Echo")],
            None,
            Some("https://lh3.googleusercontent.com/artE1=w120-h120-l80-rj"),
        );

        // Prior year baseline so year-over-year comparison succeeds.
        record_n(&mut replay, &a_art1, 1, 60, moment(2024, 12, 20, 22));
        record_n(&mut replay, &a_art1, 20, 180, moment(2025, 6, 15, 22));

        // Jan to Mar is an Aurora era late at night.
        record_n(&mut replay, &a_art3, 4, 240, moment(2026, 1, 2, 23));
        record_n(&mut replay, &a_art1, 6, 240, moment(2026, 1, 10, 23));
        record_n(&mut replay, &a_art3, 5, 240, moment(2026, 2, 14, 22));
        record_n(&mut replay, &a_art2, 4, 240, moment(2026, 3, 5, 1));

        // Apr to Sep varies the monthly leader to exercise era coalescing.
        record_n(&mut replay, &b_no_art, 6, 200, moment(2026, 4, 8, 23));
        record_n(&mut replay, &c1, 4, 200, moment(2026, 5, 12, 23));
        record_n(&mut replay, &d1, 3, 200, moment(2026, 6, 18, 22));
        record_n(&mut replay, &b_no_art, 6, 200, moment(2026, 7, 19, 23));
        record_n(&mut replay, &b1, 6, 200, moment(2026, 8, 20, 23));
        record_n(&mut replay, &e1, 3, 200, moment(2026, 9, 9, 23));

        // Nov 1 to 5 forms a 5-day streak, with Nov 3 as the biggest day.
        record_n(&mut replay, &a_art3, 2, 180, moment(2026, 11, 1, 23));
        record_n(&mut replay, &a_art1, 2, 180, moment(2026, 11, 2, 23));
        record_n(&mut replay, &a_art1, 15, 300, moment(2026, 11, 3, 23));
        record_n(&mut replay, &b1, 3, 180, moment(2026, 11, 3, 22));
        record_n(&mut replay, &c1, 2, 180, moment(2026, 11, 4, 23));
        record_n(&mut replay, &d1, 2, 180, moment(2026, 11, 5, 23));
        record_n(&mut replay, &a_art3, 3, 240, moment(2026, 12, 10, 0));

        let mut story = replay
            .year_story(2026, moment(2027, 1, 5, 12), None)
            .unwrap();
        assert_eq!(story.year, 2026);
        assert_eq!(story.available_slides, ReplayStorySlide::ALL);
        assert_eq!(story.unique_songs, 8);
        assert_eq!(story.unique_artists, 5);
        assert_eq!(story.top_albums.len(), 3);
        assert_eq!(story.total_plays, 76);
        // 17,360,000 ms heard in 2026 against 3,600,000 in 2025.
        let expected_yoy = (17_360_000.0 - 3_600_000.0) / 3_600_000.0;
        assert!((story.year_over_year.unwrap().change - expected_yoy).abs() < 1e-9);

        // Top artists include ID-less Cobalt and fall back past Boreal's art-less top track.
        assert_eq!(story.top_artists.len(), 5);
        assert_eq!(story.top_artists[0].name, "Aurora");
        assert_eq!(story.top_artists[0].id, "aurora");
        assert_eq!(
            story.top_artists[0].thumbnail.as_deref(),
            Some("https://lh3.googleusercontent.com/artA1=w240-h240-l80-rj")
        );
        let boreal = story
            .top_artists
            .iter()
            .find(|a| a.name == "Boreal")
            .unwrap();
        assert_eq!(
            boreal.thumbnail.as_deref(),
            Some("https://lh3.googleusercontent.com/artB1=w240-h240-l80-rj")
        );
        assert!(story.top_artists.iter().any(|a| a.id == "cobalt"));

        // Soundtrack tracks use top songs.
        assert_eq!(story.soundtrack_tracks.len(), 5);
        assert_eq!(story.soundtrack_tracks[0].id, story.top_songs[0].track.id);

        // Monthly arc and eras.
        assert_eq!(story.busiest_month_index, Some(10));
        assert_eq!(story.months.iter().filter(|m| m.minutes > 0).count(), 11);
        assert_eq!(
            story.eras,
            vec![
                ListeningEra {
                    id: 0,
                    start_month: 1,
                    end_month: 3,
                    kind: EraKind::Artist("Aurora".into()),
                },
                ListeningEra {
                    id: 1,
                    start_month: 4,
                    end_month: 6,
                    kind: EraKind::Phase(EraPhase::Exploration),
                },
                ListeningEra {
                    id: 2,
                    start_month: 7,
                    end_month: 9,
                    kind: EraKind::Phase(EraPhase::Exploration),
                },
                ListeningEra {
                    id: 3,
                    start_month: 11,
                    end_month: 12,
                    kind: EraKind::Artist("Aurora".into()),
                },
            ]
        );

        // Biggest day has verified daily detail.
        let binge = story.biggest_day.as_ref().unwrap();
        assert_eq!(binge.date, date(2026, 11, 3));
        assert_eq!(binge.track_scope, BingeTrackScope::ThatDay);
        assert_eq!(binge.plays, Some(18));
        assert_eq!(binge.top_track.as_ref().unwrap().track.id, "a1");

        // Jan 2 was pruned from daily (> 100 days before Dec 10), so opening track uses month top.
        let opening = story.opening_track.as_ref().unwrap();
        assert_eq!(opening.precision, OpeningPrecision::FirstActiveDayMonthTop);
        assert_eq!(opening.month, 1);
        assert_eq!(opening.date, Some(date(2026, 1, 2)));
        assert_eq!(opening.track.id, "a1");

        // Rhythm and consistency.
        let rhythm = story.rhythm.as_ref().unwrap();
        assert_eq!(rhythm.peak_hour, 23);
        assert_eq!(rhythm.normalised_hours[23], 1.0);
        assert!(rhythm.late_night_persona_share > 0.8);

        let consistency = story.consistency.as_ref().unwrap();
        assert_eq!(consistency.elapsed_days, 365);
        assert_eq!(consistency.longest_streak, 5);
        assert_eq!(
            consistency
                .weekly_intensity
                .iter()
                .copied()
                .fold(0.0, f64::max),
            1.0
        );
        let range = consistency.streak_week_range.as_ref().unwrap();
        assert!((*range.start()..=*range.end()).all(|w| consistency.weekly_intensity[w] > 0.0));

        // Persona and non-conflicting secondary traits.
        let persona = story.persona.as_ref().unwrap();
        assert_eq!(persona.primary.kind, PersonaKind::NightOwl);
        assert!(persona.secondary.len() <= 2);
        assert!(
            persona
                .secondary
                .iter()
                .all(|t| t.kind != PersonaKind::EarlyBird)
        );
        assert!(persona.secondary.iter().all(|t| t.score >= 0.25));

        // Applying artist thumbnails patches top artists in place.
        let portrait = "https://lh3.googleusercontent.com/aurora=w240-h240-p-l80-rj".to_owned();
        let map = HashMap::from([("UCa".to_owned(), portrait.clone())]);
        assert!(story.applying_artist_thumbnails(&map));
        assert_eq!(
            story.top_artists[0].thumbnail.as_deref(),
            Some(portrait.as_str())
        );
        assert!(!story.applying_artist_thumbnails(&map));
    }

    #[test]
    fn sparse_single_play_and_exact_day_precisions() {
        let mut replay = Replay::default();
        let only = make_track(
            "only",
            Some("Solo"),
            &[],
            None,
            Some("https://lh3.googleusercontent.com/solo=w120-h120-l80-rj"),
        );
        record_n(&mut replay, &only, 1, 180, moment(2026, 6, 4, 14));

        let story = replay
            .year_story(2026, moment(2026, 6, 10, 12), None)
            .unwrap();
        assert_eq!(
            story.opening_track.as_ref().unwrap().precision,
            OpeningPrecision::ExactDaySingleTrack
        );
        assert_eq!(
            story.opening_track.as_ref().unwrap().date,
            Some(date(2026, 6, 4))
        );
        assert!(story.persona.is_none());
        assert_eq!(story.eras.len(), 1);
        assert!(
            story
                .consistency
                .as_ref()
                .unwrap()
                .streak_week_range
                .is_none()
        );
        assert_eq!(
            story.available_slides,
            vec![
                ReplayStorySlide::Cover,
                ReplayStorySlide::Totals,
                ReplayStorySlide::FirstPlay,
                ReplayStorySlide::TopSongs,
                ReplayStorySlide::MonthlyArc,
                ReplayStorySlide::Rhythm,
                ReplayStorySlide::Finale,
            ]
        );

        let second = make_track("second", Some("Second"), &[], None, None);
        record_n(&mut replay, &second, 2, 120, moment(2026, 6, 4, 15));
        let updated = replay
            .year_story(2026, moment(2026, 6, 10, 12), None)
            .unwrap();
        assert_eq!(
            updated.opening_track.as_ref().unwrap().precision,
            OpeningPrecision::ExactDayTopTrack
        );
        assert_eq!(updated.opening_track.as_ref().unwrap().track.id, "second");
    }

    #[test]
    fn legacy_and_partial_days_and_daily_mismatch_degrade_cleanly() {
        let legacy_json = r#"{
            "months": [
                {"month": {"year": 2026, "month": 4}, "songs": {"s1": {"plays": 12, "ms": 2400000}, "s2": {"plays": 3, "ms": 600000}}, "total": {"plays": 15, "ms": 3000000}},
                {"month": {"year": 2026, "month": 2}, "songs": {"s1": {"plays": 8, "ms": 1600000}}, "total": {"plays": 8, "ms": 1600000}}
            ],
            "tracks": {
                "s1": {"id": "s1", "title": "Legacy Hit", "artists": [{"id": "UC1", "name": "Old Guard"}]},
                "s2": {"id": "s2", "title": "Deep Cut", "artists": [{"id": "UC1", "name": "Old Guard"}]}
            }
        }"#;
        let legacy: Replay = serde_json::from_str(legacy_json).unwrap();
        let story = legacy
            .year_story(2026, moment(2026, 12, 31, 12), None)
            .unwrap();
        assert!(story.consistency.is_none());
        assert!(story.biggest_day.is_none());
        assert!(story.rhythm.is_none());
        let opening = story.opening_track.as_ref().unwrap();
        assert_eq!(opening.precision, OpeningPrecision::FirstActiveMonthTop);
        assert_eq!(opening.date, None);
        assert_eq!(opening.month, 2);
        let persona = story.persona.as_ref().unwrap();
        assert!(!matches!(
            persona.primary.kind,
            PersonaKind::NightOwl
                | PersonaKind::EarlyBird
                | PersonaKind::StreakKeeper
                | PersonaKind::MarathonListener
        ));

        // Partial days (only December has days/hours, January does not).
        let partial_json = r#"{
            "months": [
                {"month": {"year": 2026, "month": 12}, "songs": {"m12": {"plays": 4, "ms": 600000}}, "total": {"plays": 4, "ms": 600000}, "days": {"1": {"plays": 4, "ms": 600000}}, "hours": {"12": {"plays": 4, "ms": 600000}}},
                {"month": {"year": 2026, "month": 1}, "songs": {"m1": {"plays": 4, "ms": 600000}}, "total": {"plays": 4, "ms": 600000}}
            ],
            "tracks": {
                "m1": {"id": "m1", "title": "Jan"},
                "m12": {"id": "m12", "title": "Dec"}
            }
        }"#;
        let partial: Replay = serde_json::from_str(partial_json).unwrap();
        let p_story = partial
            .year_story(2026, moment(2026, 12, 31, 12), None)
            .unwrap();
        assert!(p_story.biggest_day.is_none());
        assert!(p_story.consistency.is_none());
        assert!(p_story.rhythm.is_none());
        assert_eq!(
            p_story.opening_track.as_ref().unwrap().precision,
            OpeningPrecision::FirstActiveMonthTop
        );
        assert_eq!(p_story.opening_track.as_ref().unwrap().month, 1);

        // Daily ms mismatch drops exact-day claims on both binge day and opening track.
        let jd = date(2026, 3, 1).to_julian_day();
        let mismatch_json = format!(
            r#"{{
                "months": [{{"month": {{"year": 2026, "month": 3}}, "songs": {{"s1": {{"plays": 5, "ms": 900000}}}}, "total": {{"plays": 5, "ms": 900000}}, "days": {{"1": {{"plays": 3, "ms": 600000}}, "2": {{"plays": 2, "ms": 300000}}}}}}],
                "daily": [{{"day": {jd}, "songs": {{"s1": {{"plays": 2, "ms": 300000}}}}, "total": {{"plays": 2, "ms": 300000}}}}],
                "tracks": {{"s1": {{"id": "s1", "title": "Fallback Song"}}}}
            }}"#
        );
        let mismatch: Replay = serde_json::from_str(&mismatch_json).unwrap();
        let m_story = mismatch
            .year_story(2026, moment(2026, 12, 31, 12), None)
            .unwrap();
        assert_eq!(
            m_story.biggest_day.as_ref().unwrap().track_scope,
            BingeTrackScope::ThatMonth
        );
        assert_eq!(m_story.biggest_day.as_ref().unwrap().plays, None);
        assert_eq!(
            m_story.opening_track.as_ref().unwrap().precision,
            OpeningPrecision::FirstActiveDayMonthTop
        );
    }

    #[test]
    fn leap_year_monday_first_weeks_streaks_and_elapsed_days() {
        let mut replay = Replay::default();
        let song = make_track("leap", Some("Leap"), &[], None, None);
        record_n(&mut replay, &song, 2, 300, moment(2024, 2, 29, 10));
        record_n(&mut replay, &song, 1, 120, moment(2024, 3, 1, 10));
        record_n(&mut replay, &song, 1, 120, moment(2024, 12, 31, 10));

        let story = replay
            .year_story(2024, moment(2025, 1, 1, 12), None)
            .unwrap();
        let c = story.consistency.as_ref().unwrap();
        assert_eq!(c.elapsed_days, 366);
        assert_eq!(c.weekly_intensity.len(), 53);
        assert_eq!(c.weekly_intensity[8], 1.0);
        assert_eq!(c.longest_streak, 2);
        assert_eq!(c.streak_week_range, Some(8..=8));
        // Feb 29 2024 is Thursday (index 3, Monday-first) with 600s > Friday 120s.
        assert_eq!(c.best_weekday, 3);

        // Leap year starting on Sunday (2012) spans 54 Monday-first weeks.
        let mut leap54 = Replay::default();
        record_n(&mut leap54, &song, 1, 180, moment(2012, 12, 30, 12));
        record_n(&mut leap54, &song, 1, 180, moment(2012, 12, 31, 12));
        let c54 = leap54
            .year_story(2012, moment(2012, 12, 31, 20), None)
            .unwrap()
            .consistency
            .unwrap();
        assert_eq!(c54.weekly_intensity.len(), 54);
        assert!(c54.weekly_intensity[53] > 0.0);
        assert_eq!(c54.streak_week_range, Some(52..=53));

        // Year in progress counts elapsed days up to today, clamped >= active_days.
        let mut mid = Replay::default();
        record_n(&mut mid, &song, 1, 180, moment(2026, 1, 1, 12));
        record_n(&mut mid, &song, 1, 180, moment(2026, 1, 2, 12));
        record_n(&mut mid, &song, 1, 180, moment(2026, 1, 3, 12));
        let c_mid = mid
            .year_story(2026, moment(2026, 1, 2, 18), None)
            .unwrap()
            .consistency
            .unwrap();
        assert_eq!(c_mid.active_days, 3);
        assert_eq!(c_mid.elapsed_days, 3);
    }

    #[test]
    fn case_only_dup_artists_shared_channels_and_collage_dedup() {
        let mut replay = Replay::default();
        let dup_song = make_track(
            "d1",
            Some("Duet"),
            &[(None, "nova"), (Some("UC1"), "Nova")],
            None,
            Some("https://lh3.googleusercontent.com/sharedCover=w120-h120-l80-rj"),
        );
        let variant_song = make_track(
            "d2",
            Some("Duet"),
            &[(Some("UCsame"), "Alias One")],
            None,
            Some("//lh3.googleusercontent.com/sharedCover=w544-h544-l80-rj"),
        );
        let shared_chan = make_track(
            "d3",
            Some("Other"),
            &[(Some("UCsame"), "Alias Two")],
            None,
            Some("https://lh3.googleusercontent.com/distinct=w240-h240-l80-rj"),
        );
        record_n(&mut replay, &dup_song, 3, 180, moment(2026, 5, 1, 10));
        record_n(&mut replay, &variant_song, 3, 180, moment(2026, 5, 2, 10));
        record_n(&mut replay, &shared_chan, 2, 180, moment(2026, 5, 3, 10));

        let story = replay
            .year_story(2026, moment(2026, 12, 31, 12), None)
            .unwrap();
        assert_eq!(
            story
                .top_songs
                .iter()
                .map(|s| s.track.id.as_str())
                .collect::<Vec<_>>(),
            ["d1", "d2", "d3"]
        );
        let nova = story.top_artists.iter().find(|a| a.id == "nova").unwrap();
        assert_eq!(nova.plays, 3, "case-only duplicate counted once");
        assert_eq!(nova.channel_id.as_deref(), Some("UC1"));
        let artist_ids: Vec<&str> = story.top_artists.iter().map(|a| a.id.as_str()).collect();
        assert!(artist_ids.contains(&"alias one") && artist_ids.contains(&"alias two"));
        assert_eq!(story.collage_thumbnails.len(), 2, "FIFE variants dedupe");
        assert_eq!(story.finale_thumbnails.len(), 2);
    }

    #[test]
    fn eras_handle_islands_and_all_four_phases() {
        let mut islands = Replay::default();
        for (m, mins) in [(1, 10u64), (3, 50), (5, 20), (7, 40), (9, 30), (11, 60)] {
            let t = make_track(
                &format!("i{m}"),
                None,
                &[(Some(&format!("UCi{m}")), &format!("Island {m}"))],
                None,
                None,
            );
            record_n(&mut islands, &t, 1, mins * 60, moment(2026, m, 10, 12));
        }
        let island_story = islands
            .year_story(2026, moment(2026, 12, 31, 12), None)
            .unwrap();
        assert_eq!(
            island_story
                .eras
                .iter()
                .map(|e| e.start_month)
                .collect::<Vec<_>>(),
            [3, 7, 9, 11]
        );

        let mut phases = Replay::default();
        for (m, mins) in [
            (1, 100u64),
            (2, 100),
            (4, 60),
            (5, 60),
            (7, 35),
            (8, 35),
            (10, 10),
            (11, 10),
        ] {
            let t = make_track(
                &format!("p{m}"),
                None,
                &[(Some(&format!("UCp{m}")), &format!("Phase {m}"))],
                None,
                None,
            );
            record_n(&mut phases, &t, 1, mins * 60, moment(2026, m, 10, 12));
        }
        let phase_story = phases
            .year_story(2026, moment(2026, 12, 31, 12), None)
            .unwrap();
        assert_eq!(
            phase_story.eras.iter().map(|e| &e.kind).collect::<Vec<_>>(),
            vec![
                &EraKind::Phase(EraPhase::PeakSeason),
                &EraKind::Phase(EraPhase::HeavyRotation),
                &EraKind::Phase(EraPhase::Exploration),
                &EraKind::Phase(EraPhase::ChillPhase),
            ]
        );
    }

    #[test]
    fn personas_cover_all_nine_traits_conflicts_honesty_floor_and_novelty() {
        let end = moment(2026, 12, 31, 12);

        // 1. NightOwl vs EarlyBird conflict.
        let mut night = Replay::default();
        for i in 1..=4u32 {
            let t = make_track(&format!("n{i}"), None, &[], None, None);
            record_n(
                &mut night,
                &t,
                if i <= 3 { 3 } else { 2 },
                180,
                moment(2026, 5, 1, 23),
            );
            record_n(
                &mut night,
                &t,
                if i <= 3 { 2 } else { 3 },
                180,
                moment(2026, 5, 1, 8),
            );
        }
        let np = night.year_story(2026, end, None).unwrap().persona.unwrap();
        assert_eq!(np.primary.kind, PersonaKind::NightOwl);
        assert!(
            np.secondary
                .iter()
                .all(|t| t.kind != PersonaKind::EarlyBird)
        );

        // 2. EarlyBird.
        let mut early = Replay::default();
        record_n(
            &mut early,
            &make_track("e1", None, &[], None, None),
            5,
            10,
            moment(2026, 5, 1, 8),
        );
        record_n(
            &mut early,
            &make_track("e2", None, &[], None, None),
            5,
            10,
            moment(2026, 5, 1, 8),
        );
        let ep = early.year_story(2026, end, None).unwrap().persona.unwrap();
        assert_eq!(ep.primary.kind, PersonaKind::EarlyBird);
        assert_eq!(
            ep.primary.evidence,
            PersonaEvidence::MorningShare {
                percent: 100,
                peak_hour: 8
            }
        );

        // 3. ObsessiveLooper.
        let mut looper = Replay::default();
        record_n(
            &mut looper,
            &make_track("l", Some("Loop Hit"), &[], None, None),
            40,
            10,
            moment(2026, 5, 1, 14),
        );
        let lp = looper.year_story(2026, end, None).unwrap().persona.unwrap();
        assert_eq!(lp.primary.kind, PersonaKind::ObsessiveLooper);
        assert_eq!(
            lp.primary.evidence,
            PersonaEvidence::TopSongReplay {
                title: "Loop Hit".into(),
                plays: 40,
                share_percent: 100
            }
        );

        // 4. StreakKeeper.
        let mut streak = Replay::default();
        let jan1 = date(2026, 1, 1);
        for d in 0..35i64 {
            let dt = (jan1 + time::Duration::days(d))
                .with_hms(14, 0, 0)
                .unwrap()
                .assume_utc();
            record_n(
                &mut streak,
                &make_track(&format!("sk{}", d % 4), None, &[], None, None),
                1,
                10,
                dt,
            );
        }
        let sp = streak
            .year_story(2026, moment(2026, 2, 5, 12), None)
            .unwrap()
            .persona
            .unwrap();
        assert_eq!(sp.primary.kind, PersonaKind::StreakKeeper);
        assert_eq!(
            sp.primary.evidence,
            PersonaEvidence::LongestStreak {
                days: 35,
                active_days: 35
            }
        );

        // 5. DeepDiver with name tie-break.
        let mut diver = Replay::default();
        for i in 1..=28 {
            record_n(
                &mut diver,
                &make_track(
                    &format!("al{i}"),
                    None,
                    &[(Some("UCa"), "Alpha")],
                    None,
                    None,
                ),
                5,
                1,
                moment(2026, 5, 1, 14),
            );
            record_n(
                &mut diver,
                &make_track(
                    &format!("be{i}"),
                    None,
                    &[(Some("UCb"), "Beta")],
                    None,
                    None,
                ),
                5,
                1,
                moment(2026, 5, 1, 14),
            );
        }
        let dp = diver.year_story(2026, end, None).unwrap().persona.unwrap();
        assert_eq!(dp.primary.kind, PersonaKind::DeepDiver);
        assert_eq!(
            dp.primary.evidence,
            PersonaEvidence::ArtistDepth {
                artist: "Alpha".into(),
                songs: 28,
                plays: 140
            }
        );

        // 6. AlbumDevotee.
        let mut devotee = Replay::default();
        for i in 1..=12 {
            let t = make_track(
                &format!("lp{i}"),
                None,
                &[(Some(&format!("UC{}", i % 4)), &format!("Band {}", i % 4))],
                Some(("lp1", "Masterwork")),
                None,
            );
            record_n(&mut devotee, &t, 1, 10, moment(2026, 5, 1, 14));
        }
        let ap = devotee
            .year_story(2026, end, None)
            .unwrap()
            .persona
            .unwrap();
        assert_eq!(ap.primary.kind, PersonaKind::AlbumDevotee);
        assert_eq!(
            ap.primary.evidence,
            PersonaEvidence::TopAlbumShare {
                album: "Masterwork".into(),
                plays: 12,
                share_percent: 100
            }
        );

        // 7. MarathonListener.
        let mut marathon = Replay::default();
        for i in 1..=4 {
            let t = make_track(&format!("ma{i}"), None, &[], None, None);
            record_n(&mut marathon, &t, 1, 3_000, moment(2026, 5, 1, 14));
            record_n(&mut marathon, &t, 1, 7_500, moment(2026, 5, 2, 14));
        }
        let mp = marathon
            .year_story(2026, end, None)
            .unwrap()
            .persona
            .unwrap();
        assert_eq!(mp.primary.kind, PersonaKind::MarathonListener);
        assert_eq!(
            mp.primary.evidence,
            PersonaEvidence::DailyAverage {
                minutes_per_active_day: 350,
                binge_minutes: 500
            }
        );

        // 8. Explorer.
        let mut explorer = Replay::default();
        for i in 1..=30 {
            let t = make_track(
                &format!("ex{i}"),
                None,
                &[(Some(&format!("UCe{i}")), &format!("Solo {i}"))],
                None,
                None,
            );
            record_n(&mut explorer, &t, 1, 10, moment(2026, 5, 1, 14));
        }
        let xp = explorer
            .year_story(2026, end, None)
            .unwrap()
            .persona
            .unwrap();
        assert_eq!(xp.primary.kind, PersonaKind::Explorer);
        assert_eq!(
            xp.primary.evidence,
            PersonaEvidence::Variety {
                unique_songs: 30,
                unique_artists: 30
            }
        );

        // 9. Loyalist + Explorer novelty gating (large library played on repeat is Loyalist).
        let mut loyal = Replay::default();
        for m in 1..=6u8 {
            let lead = make_track(
                &format!("lead{m}"),
                None,
                &[(Some("UClead"), "Lead")],
                None,
                None,
            );
            record_n(&mut loyal, &lead, 100, 1, moment(2026, m, 1, 14));
        }
        for i in 0..114 {
            let other = make_track(
                &format!("o{i}"),
                None,
                &[(
                    Some(&format!("UCo{}", i % 39)),
                    &format!("Other {}", i % 39),
                )],
                None,
                None,
            );
            for m in 1..=12u8 {
                let times = if m == 7 && i < 32 { 2 } else { 1 };
                record_n(&mut loyal, &other, times, 1, moment(2026, m, 1, 14));
            }
        }
        let loyal_story = loyal.year_story(2026, end, None).unwrap();
        assert_eq!(loyal_story.total_plays, 2_000);
        let lp2 = loyal_story.persona.unwrap();
        assert_eq!(lp2.primary.kind, PersonaKind::Loyalist);
        assert_eq!(
            lp2.primary.evidence,
            PersonaEvidence::TopArtistDominance {
                artist: "Lead".into(),
                share_percent: 30,
                era_months: 6
            }
        );

        // Honesty floor and sparse fallback.
        let mut below = Replay::default();
        record_n(
            &mut below,
            &make_track("b1", None, &[], None, None),
            4,
            135,
            moment(2026, 5, 1, 14),
        );
        assert!(below.year_story(2026, end, None).unwrap().persona.is_none());

        let mut ten_mins = Replay::default();
        record_n(
            &mut ten_mins,
            &make_track("m1", None, &[], None, None),
            1,
            600,
            moment(2026, 5, 1, 14),
        );
        let fallback = ten_mins
            .year_story(2026, end, None)
            .unwrap()
            .persona
            .unwrap();
        assert_eq!(fallback.primary.kind, PersonaKind::Explorer);
        assert_eq!(
            fallback.primary.evidence,
            PersonaEvidence::Variety {
                unique_songs: 1,
                unique_artists: 0
            }
        );

        // Precomputed YoY Some(None) skips calculation, Some(Some(0.42)) overrides it.
        let overridden = loyal.year_story(2026, end, Some(Some(0.42))).unwrap();
        assert_eq!(overridden.year_over_year.unwrap().change, 0.42);
        assert!(
            loyal
                .year_story(2026, end, Some(None))
                .unwrap()
                .year_over_year
                .is_none()
        );
    }
}
