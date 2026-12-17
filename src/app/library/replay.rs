//! Replay's page: what played most on this PC in a month, a year or ever,
//! read off the UI thread only as it opens. Its plays are saved a while
//! after the first since the last save, as the file runs to megabytes.

mod history_import;
mod story_render;

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    rc::{Rc, Weak},
    time::{Duration, Instant},
};

use slint::{
    ComponentHandle, Image, Model, ModelRc, PhysicalSize, SharedString, Timer, TimerMode, VecModel,
};
use tokio::task::AbortHandle;

pub(in crate::app) use history_import::HistoryImportState;
use story_render::{
    EXPORT_H, EXPORT_W, LIVE_BACKDROP_H, LIVE_BACKDROP_W, LIVE_COVER_H, LIVE_COVER_W, Rgb,
    StoryPalette, StoryPaletteCache, extract_vivid_from_rgba, render_backdrop,
    render_consistency_pulse, render_cover_backdrop, render_monthly_spectrum, render_rhythm_dial,
    render_vu_meter,
};

use crate::app::{
    App,
    browse::items::track_row_with,
    local_now,
    now_playing::lyric_card::{self, Picture},
};
use crate::{
    Api as ApiGlobal, Icons, MilestoneTile, RangeDay, ReplayBar, ReplayCardWindow, ReplayDay,
    ReplayExtras, ReplayRange, ReplayStory, RowItem, RowKind, StoryDaypart, StoryEra, StoryMetric,
    StoryRow, StoryTrait, Theme,
    api::{
        self, CardKind, CardLayout, Header, Page, QueueMode, ReplayDays, ReplayMonth, ReplayPeriod,
        Route, Section,
    },
    downloads::Downloads,
    i18n::{self, tr, trn},
    images,
    lru::LruCache,
    platform::{file_dialog::Pick, network},
    settings::{
        BingeTrackScope, Daypart, Episodes, EraKind, EraPhase, Milestones, OpeningPrecision,
        PersonaEvidence, PersonaKind, Replay, ReplayArtist, ReplayStorySlide, ReplayYearStory,
        Summary, oldest_kept_date,
    },
};

const SAVE_AFTER: Duration = Duration::from_secs(15 * 60);
/// Songs, artists and albums each.
const TOP: usize = 10;
/// Of each in the story.
const LISTED: usize = 5;
/// Top milestone songs shown as tiles.
const MILESTONE_SONGS: usize = 5;
/// Top songs on an artist's page.
const ARTIST_REPLAY_TOP: usize = 5;
/// Maximum precomputed year stories kept in memory.
const STORY_CACHE_CAP: usize = 4;
/// Auto-advance duration per insight slide (Cover and Finale stay put).
const STORY_SLIDE_SECS: f32 = 7.0;
const STORY_TICK: Duration = Duration::from_millis(50);
const HOLD_DIM_DELAY: Duration = Duration::from_millis(250);
const PREFETCH_NEXT_DELAY: Duration = Duration::from_millis(80);
const PREFETCH_NEXT2_DELAY: Duration = Duration::from_millis(150);

struct ReplayData {
    periods: Vec<ReplayPeriod>,
    summary: Option<Summary>,
    year: Option<(i32, [u64; 12])>,
    story: Option<(StoryCacheKey, ReplayYearStory)>,
    days: Option<(ReplayMonth, Vec<u64>)>,
    clock: Option<[u64; 24]>,
    week: Option<[u64; 7]>,
    change: Option<(f64, u32)>,
    milestones: Milestones,
}

fn format_hour(hour: usize) -> String {
    format!("{hour:02}:00")
}

fn month_short_name(index: usize) -> &'static str {
    match index {
        0 => tr!("Jan"),
        1 => tr!("Feb"),
        2 => tr!("Mar"),
        3 => tr!("Apr"),
        4 => tr!("May"),
        5 => tr!("Jun"),
        6 => tr!("Jul"),
        7 => tr!("Aug"),
        8 => tr!("Sep"),
        9 => tr!("Oct"),
        10 => tr!("Nov"),
        _ => tr!("Dec"),
    }
}

/// A Monday-first month padded to whole weeks, `make` taking `None` for blanks.
fn month_grid_cells<T>(
    month: ReplayMonth,
    mut make: impl FnMut(Option<(usize, time::Date)>) -> T,
) -> Option<(Vec<T>, i32)> {
    let m = time::Month::try_from(month.month).ok()?;
    let first = time::Date::from_calendar_date(month.year, m, 1).ok()?;
    let blanks = usize::from(first.weekday().number_days_from_monday());
    let day_count = usize::from(m.length(month.year));
    let rows = (blanks + day_count).div_ceil(7);
    let mut cells = Vec::with_capacity(rows * 7);
    for slot in 0..rows * 7 {
        let cell = if slot < blanks || slot >= blanks + day_count {
            make(None)
        } else {
            let offset = slot - blanks;
            let date = first + time::Duration::days(offset as i64);
            make(Some((offset, date)))
        };
        cells.push(cell);
    }
    Some((cells, rows as i32))
}

/// Builds a Monday-first calendar grid padded to full 7-day rows, plus its peak day.
fn calendar_grid(
    month: ReplayMonth,
    minutes: &[u64],
) -> Option<(Vec<ReplayDay>, i32, String, u64)> {
    let (best_idx, peak) = busiest(minutes);
    if peak == 0 {
        return None;
    }
    let mut peak_date = None;
    let (cells, rows) = month_grid_cells(month, |slot| match slot {
        None => ReplayDay {
            label: SharedString::new(),
            share: 0.0,
            active: false,
            blank: true,
        },
        Some((day_idx, date)) => {
            if day_idx == best_idx {
                peak_date = Some(date);
            }
            let heard = minutes.get(day_idx).copied().unwrap_or(0);
            ReplayDay {
                label: (day_idx + 1).to_string().into(),
                share: heard as f32 / peak as f32,
                active: heard > 0,
                blank: false,
            }
        }
    })?;
    let peak_day = peak_date.map(i18n::weekday_date).unwrap_or_default();
    Some((cells, rows, peak_day, peak))
}

fn month_bars(months: &[u64; 12]) -> Option<(Vec<ReplayBar>, String, u64)> {
    let (best_idx, peak) = busiest(months);
    if peak == 0 {
        return None;
    }
    let bars = months
        .iter()
        .enumerate()
        .map(|(i, &m)| ReplayBar {
            share: m as f32 / peak as f32,
            best: i == best_idx,
            label: month_short_name(i).into(),
        })
        .collect();
    Some((bars, month_name(best_idx as u8 + 1), peak))
}

/// Unlabelled bars against the busiest, the first of a tie, with its index and minutes.
fn peak_bars(minutes: &[u64]) -> Option<(Vec<ReplayBar>, usize, u64)> {
    let (best_idx, peak) = busiest(minutes);
    if peak == 0 {
        return None;
    }
    let bars = minutes
        .iter()
        .enumerate()
        .map(|(i, &m)| ReplayBar {
            share: m as f32 / peak as f32,
            best: i == best_idx,
            label: SharedString::new(),
        })
        .collect();
    Some((bars, best_idx, peak))
}

fn clock_bars(hours: &[u64; 24]) -> Option<(Vec<ReplayBar>, String, u64)> {
    let (bars, best, peak) = peak_bars(hours)?;
    Some((bars, tr!("Most around {}", format_hour(best)), peak))
}

/// Unlabelled, as the page gives them the calendar's day letters; Monday first.
fn week_bars(week: &[u64; 7]) -> Option<(Vec<ReplayBar>, String, u64)> {
    let (bars, best, peak) = peak_bars(week)?;
    let day = time::Weekday::Monday.nth_next(best as u8);
    Some((bars, i18n::weekday(day).into(), peak))
}

fn milestone_tiles(milestones: &Milestones) -> Vec<MilestoneTile> {
    let mut tiles = Vec::new();
    if let Some(hours) = milestones.hours {
        tiles.push(MilestoneTile {
            value: trn!("{n} hour", "{n} hours", hours).into(),
            label: tr!("Listened").into(),
        });
    }
    if milestones.streak > 1 {
        tiles.push(MilestoneTile {
            value: trn!("{n} day", "{n} days", u64::from(milestones.streak)).into(),
            label: tr!("In a row so far").into(),
        });
    }
    if milestones.longest_streak > milestones.streak.max(1) {
        tiles.push(MilestoneTile {
            value: trn!("{n} day", "{n} days", u64::from(milestones.longest_streak)).into(),
            label: tr!("Your longest run").into(),
        });
    }
    for song in &milestones.songs {
        tiles.push(MilestoneTile {
            value: api::plays(u64::from(song.plays)).into(),
            label: song.track.title.as_str().into(),
        });
    }
    if let Some((name, months)) = &milestones.artist_run {
        tiles.push(MilestoneTile {
            value: name.as_str().into(),
            label: trn!(
                "Top artist {n} month running",
                "Top artist {n} months running",
                u64::from(*months)
            )
            .into(),
        });
    }
    for top in &milestones.top_artists {
        tiles.push(MilestoneTile {
            value: top.artist.title.as_str().into(),
            label: tr!("Top artist of {}", top.year).into(),
        });
    }
    tiles
}

/// A whole percent, always signed, so a change rounding to nothing shows as "+0%".
fn change_tile((change, days): (f64, u32)) -> MilestoneTile {
    let percent = format!("{:+}", (change * 100.0).round() as i64);
    MilestoneTile {
        value: tr!("{}%", percent).into(),
        label: trn!(
            "Against the {n} day before",
            "Against the {n} days before",
            u64::from(days)
        )
        .into(),
    }
}

pub(in crate::app) fn this_month() -> ReplayMonth {
    ReplayMonth::from(local_now().date())
}

/// The Replay date range picker, kept apart from the UI so tests can drive it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct RangePickerState {
    pub from: time::Date,
    pub through: time::Date,
    pub viewing: ReplayMonth,
    pub min: time::Date,
    pub max: time::Date,
    /// Choosing the end of the range, not its start.
    pub picking_to: bool,
}

impl RangePickerState {
    pub(in crate::app) fn new_for(period: ReplayPeriod, today: time::Date) -> Self {
        let min = oldest_kept_date(today);
        let max = today;
        let (from, through) = match period {
            ReplayPeriod::Days(days) => {
                let a = days.from().clamp(min, max);
                let b = days.through().clamp(min, max);
                (a.min(b), a.max(b))
            }
            _ => (today, today),
        };
        Self {
            from,
            through,
            viewing: ReplayMonth::from(from),
            min,
            max,
            picking_to: false,
        }
    }

    pub(in crate::app) fn can_prev(&self) -> bool {
        self.viewing > ReplayMonth::from(self.min)
    }

    pub(in crate::app) fn can_next(&self) -> bool {
        self.viewing < ReplayMonth::from(self.max)
    }

    pub(in crate::app) fn step_month(&mut self, delta: i32) {
        let to_months = |m: ReplayMonth| m.year * 12 + i32::from(m.month - 1);
        let min_m = to_months(ReplayMonth::from(self.min));
        let max_m = to_months(ReplayMonth::from(self.max));
        let total = to_months(self.viewing)
            .saturating_add(delta)
            .clamp(min_m, max_m);
        self.viewing = ReplayMonth {
            year: total.div_euclid(12),
            month: (total.rem_euclid(12) + 1) as u8,
        };
    }

    pub(in crate::app) fn pick_day(&mut self, day: u8) {
        let Ok(month) = time::Month::try_from(self.viewing.month) else {
            return;
        };
        let Ok(picked) = time::Date::from_calendar_date(self.viewing.year, month, day) else {
            return;
        };
        if picked < self.min || picked > self.max {
            return;
        }
        if !self.picking_to {
            self.from = picked;
            if picked > self.through {
                self.through = picked;
            }
            self.picking_to = true;
        } else if picked < self.from {
            self.from = picked;
            self.through = picked;
        } else {
            self.through = picked;
            self.picking_to = false;
        }
    }

    pub(in crate::app) fn days_range(&self) -> ReplayDays {
        ReplayDays::new(self.from, self.through)
    }
}

fn format_range_date(date: time::Date) -> String {
    i18n::day_month_year(&i18n::day_month(date), date.year())
}

fn range_calendar_grid(state: &RangePickerState) -> (Vec<RangeDay>, i32) {
    month_grid_cells(state.viewing, |slot| match slot {
        None => RangeDay {
            label: SharedString::new(),
            day: 0,
            blank: true,
            disabled: false,
            edge: false,
            in_range: false,
        },
        Some((offset, date)) => {
            let day = (offset + 1) as u8;
            let disabled = date < state.min || date > state.max;
            let edge = !disabled && (date == state.from || date == state.through);
            let in_range = !disabled && !edge && date > state.from && date < state.through;
            RangeDay {
                label: day.to_string().into(),
                day: i32::from(day),
                blank: false,
                disabled,
                edge,
                in_range,
            }
        }
    })
    .unwrap_or_default()
}

fn build_artist_replay_rows(
    found: &ReplayArtist,
    section_index: Option<usize>,
    downloads: &Downloads,
    episodes: &Episodes,
    selected: &HashSet<String>,
    download_failed: impl Fn(&str) -> bool,
) -> Vec<RowItem> {
    let extra = if section_index.is_some() {
        1 + found.songs.len()
    } else {
        0
    };
    let mut rows = Vec::with_capacity(2 + extra);
    rows.push(RowItem {
        kind: RowKind::Title,
        title: tr!("You and this artist").into(),
        sort_index: -1,
        section: -1,
        ..Default::default()
    });
    rows.push(RowItem {
        kind: RowKind::ArtistReplay,
        label: trn!("{n} minute listened", "{n} minutes listened", found.minutes).into(),
        title: format!(
            "{}  \u{2022}  {}",
            api::plays(found.plays),
            tr!("#{} of your artists", found.rank),
        )
        .into(),
        section: -1,
        ..Default::default()
    });
    if let Some(sec_idx) = section_index {
        rows.push(RowItem {
            kind: RowKind::Title,
            title: tr!("Your most played").into(),
            sort_index: -1,
            section: sec_idx as i32,
            ..Default::default()
        });
        for (i, track) in found.songs.iter().enumerate() {
            let mut row = track_row_with(track, i, false, sec_idx, downloads, episodes, selected);
            row.track.download_failed = download_failed(&track.id);
            rows.push(row);
        }
    }
    rows
}

struct CachedArtistReplay {
    route: Route,
    artist_id: String,
    artist_name: String,
    found: Option<ReplayArtist>,
}

thread_local! {
    /// The artist page shown's Replay, so reshowing it in place reads nothing.
    static ARTIST_REPLAY_CACHE: RefCell<Option<CachedArtistReplay>> = const { RefCell::new(None) };
}

fn is_artist_replay_section(section: &Section) -> bool {
    matches!(section, Section::Tracks { title, .. } if title == tr!("Your most played"))
}

pub(in crate::app) fn strip_artist_replay_sections(sections: &mut Vec<Section>) {
    sections.retain(|s| !is_artist_replay_section(s));
}

/// Clones the page only when it holds the section.
pub(in crate::app) fn strip_artist_replay_section(page: &mut Rc<Page>) {
    if page.sections.iter().any(is_artist_replay_section) {
        strip_artist_replay_sections(&mut Rc::make_mut(page).sections);
    }
}

/// `Some(None)` when the artist was read and never heard.
pub(in crate::app) fn cached_artist_replay(
    route: &Route,
    artist_id: &str,
    artist_name: &str,
) -> Option<Option<ReplayArtist>> {
    ARTIST_REPLAY_CACHE.with_borrow(|slot| {
        slot.as_ref()
            .filter(|c| {
                c.route == *route && c.artist_id == artist_id && c.artist_name == artist_name
            })
            .map(|c| c.found.clone())
    })
}

fn store_artist_replay_cache(
    route: Route,
    artist_id: String,
    artist_name: String,
    found: Option<ReplayArtist>,
) {
    ARTIST_REPLAY_CACHE.with_borrow_mut(|slot| {
        *slot = Some(CachedArtistReplay {
            route,
            artist_id,
            artist_name,
            found,
        });
    });
}

pub(in crate::app) fn clear_artist_replay_cache() {
    ARTIST_REPLAY_CACHE.with_borrow_mut(|slot| *slot = None);
}

/// Its rows, and its songs as the page's last section, replacing any added before.
pub(in crate::app) fn append_artist_replay_to_page(
    page: &mut Rc<Page>,
    found: &ReplayArtist,
    downloads: &Downloads,
    episodes: &Episodes,
    selected: &HashSet<String>,
    download_failed: impl Fn(&str) -> bool,
) -> Vec<RowItem> {
    strip_artist_replay_section(page);
    let section_index = (!found.songs.is_empty()).then_some(page.sections.len());
    let rows = build_artist_replay_rows(
        found,
        section_index,
        downloads,
        episodes,
        selected,
        download_failed,
    );
    if !found.songs.is_empty() {
        Rc::make_mut(page).sections.push(Section::Tracks {
            title: tr!("Your most played").to_owned(),
            tracks: found.songs.clone(),
            mode: QueueMode::Section,
            numbered: false,
        });
    }
    rows
}

/// Monday, as the calendars start their weeks.
fn week_start(today: time::Date) -> time::Date {
    let back = i64::from(today.weekday().number_days_from_monday());
    today - time::Duration::days(back)
}

fn recent_presets(today: time::Date) -> [(ReplayDays, &'static str); 4] {
    let start = week_start(today);
    [
        (ReplayDays::single(today), tr!("Today")),
        (
            ReplayDays::single(today - time::Duration::days(1)),
            tr!("Yesterday"),
        ),
        (ReplayDays::new(start, today), tr!("This week")),
        (
            ReplayDays::new(
                start - time::Duration::days(7),
                start - time::Duration::days(1),
            ),
            tr!("Last week"),
        ),
    ]
}

/// Recent days first, then months and years, and a range of the user's own last.
fn replay_choices(shown: ReplayPeriod, replay: &Replay, today: time::Date) -> Vec<ReplayPeriod> {
    let presets = recent_presets(today);
    let mut choices = Vec::with_capacity(presets.len() + 16);
    // on Monday This week matches Today, so skip the duplicate
    for (days, _) in presets {
        let period = ReplayPeriod::Days(days);
        if !choices.contains(&period) {
            choices.push(period);
        }
    }
    choices.extend(replay.periods(ReplayMonth::from(today)));
    if !choices.contains(&shown) {
        choices.push(shown);
    }
    choices
}

/// As the period pills name it.
fn title(period: ReplayPeriod, today: time::Date) -> String {
    let now = ReplayMonth::from(today);
    match period {
        ReplayPeriod::Month(month) if month == now => tr!("This month").to_owned(),
        ReplayPeriod::Year(year) if year == now.year => tr!("This year").to_owned(),
        ReplayPeriod::AllTime => tr!("All time").to_owned(),
        ReplayPeriod::Month(month) => {
            let name = month_name(month.month);
            if month.year == now.year {
                name
            } else {
                tr!("{0} {1}", name, month.year)
            }
        }
        ReplayPeriod::Year(year) => year.to_string(),
        ReplayPeriod::Days(days) => {
            if let Some((_, label)) = recent_presets(today).into_iter().find(|&(d, _)| d == days) {
                return label.to_owned();
            }
            let from = days.from();
            let through = days.through();
            if from == through {
                format_range_date(from)
            } else if from.year() == through.year() && from.year() == today.year() {
                format!("{} – {}", i18n::day_month(from), i18n::day_month(through))
            } else {
                format!(
                    "{} – {}",
                    format_range_date(from),
                    format_range_date(through),
                )
            }
        }
    }
}

/// Cache key for precomputed year stories; past years survive live plays.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct StoryCacheKey {
    year: i32,
    bulk_revision: u64,
    current_year_live_rev: Option<u64>,
    today_year: i32,
    today_ordinal: u16,
    language: &'static str,
}

impl StoryCacheKey {
    fn new(
        year: i32,
        bulk_revision: u64,
        live_revision: u64,
        today: time::Date,
        language: &'static str,
    ) -> Self {
        Self {
            year,
            bulk_revision,
            current_year_live_rev: (year == today.year()).then_some(live_revision),
            today_year: today.year(),
            today_ordinal: today.ordinal(),
            language,
        }
    }
}

/// Active year's precomputed story held while viewing a year period in Replay.
pub(in crate::app) struct Story {
    story: ReplayYearStory,
}

/// Session-scoped Replay caches: 4-entry year story LRU and artist portrait lookup state.
pub(in crate::app) struct ReplayViewCache {
    story_cache: LruCache<StoryCacheKey, ReplayYearStory>,
    confirmed_missing_artist_ids: HashSet<String>,
    skipped_artist_ids: HashSet<String>,
    artist_art_gen: u64,
}

impl Default for ReplayViewCache {
    fn default() -> Self {
        Self {
            story_cache: LruCache::new(STORY_CACHE_CAP),
            confirmed_missing_artist_ids: HashSet::new(),
            skipped_artist_ids: HashSet::new(),
            artist_art_gen: 0,
        }
    }
}

impl ReplayViewCache {
    pub(super) fn clear(&mut self) {
        self.story_cache.clear();
        self.confirmed_missing_artist_ids.clear();
        self.skipped_artist_ids.clear();
        self.artist_art_gen = self.artist_art_gen.wrapping_add(1);
    }

    fn cached_for_year(&self, year: i32) -> Option<(StoryCacheKey, ReplayYearStory)> {
        self.story_cache
            .rev_iter()
            .find(|(k, _)| k.year == year)
            .map(|(k, v)| (k.clone(), v.clone()))
    }

    fn store_story(&mut self, key: StoryCacheKey, story: ReplayYearStory) {
        // Drop any older revision for the same year so all 4 LRU slots hold distinct years.
        let year = key.year;
        self.story_cache.retain(|k, _| k.year != year);
        self.story_cache.set(key, story);
    }

    fn patch_artist_thumbnails(&mut self, found: &HashMap<String, String>) {
        if found.is_empty() {
            return;
        }
        let updated: Vec<(StoryCacheKey, ReplayYearStory)> = self
            .story_cache
            .iter()
            .filter_map(|(k, v)| {
                let mut cloned = v.clone();
                cloned
                    .applying_artist_thumbnails(found)
                    .then(|| (k.clone(), cloned))
            })
            .collect();
        for (k, v) in updated {
            self.story_cache.set(k, v);
        }
    }
}

/// Active Replay Story timers and frozen session state held directly on `App`.
#[derive(Default)]
pub(in crate::app) struct StoryRuntime {
    story_timer: Timer,
    hold_dim_timer: Timer,
    prefetch_timer_1: Timer,
    prefetch_timer_2: Timer,
    /// Coalesces cover tiles arriving together into one mosaic redraw.
    cover_timer: Timer,
    prefetch_handles: RefCell<Vec<AbortHandle>>,
    session: RefCell<Option<StorySession>>,
    /// Never reset, so a closed story's late callbacks can't match a reopened one.
    generation: Cell<u64>,
}

impl StoryRuntime {
    fn stop_timers(&self) {
        self.story_timer.stop();
        self.hold_dim_timer.stop();
        self.cover_timer.stop();
        self.prefetch_timer_1.stop();
        self.prefetch_timer_2.stop();
        for handle in self.prefetch_handles.borrow_mut().drain(..) {
            handle.abort();
        }
    }
}

/// Resumes a story the save dialog paused once the dialog's answer is handled or dropped.
struct ResumeStory(Weak<App>, u64);

impl Drop for ResumeStory {
    fn drop(&mut self) {
        if let Some(app) = self.0.upgrade() {
            app.resume_story(self.1);
        }
    }
}

struct StorySession {
    generation: u64,
    story: ReplayYearStory,
    slides: Vec<ReplayStorySlide>,
    page: usize,
    elapsed_secs: f32,
    last_tick: Option<Instant>,
    paused: bool,
    held: bool,
    hidden_paused: bool,
    exporting: bool,
    fallback_accent: Rgb,
    palette_cache: StoryPaletteCache,
    /// Decoded cover bitmaps for the angled Cover crate mosaic, in `collage_thumbnails` order.
    cover_art: Vec<Option<Picture>>,
}

impl StorySession {
    fn active_slide(&self) -> ReplayStorySlide {
        self.slides
            .get(self.page)
            .copied()
            .unwrap_or(ReplayStorySlide::Finale)
    }

    fn can_run(&self) -> bool {
        let slide = self.active_slide();
        slide != ReplayStorySlide::Cover
            && slide != ReplayStorySlide::Finale
            && self.page + 1 < self.slides.len()
            && !self.paused
            && !self.held
            && !self.hidden_paused
            && !self.exporting
    }
}

fn slide_id(slide: ReplayStorySlide) -> &'static str {
    match slide {
        ReplayStorySlide::Cover => "cover",
        ReplayStorySlide::Totals => "totals",
        ReplayStorySlide::FirstPlay => "first-play",
        ReplayStorySlide::TopSongs => "top-songs",
        ReplayStorySlide::TopArtists => "top-artists",
        ReplayStorySlide::TopAlbums => "top-albums",
        ReplayStorySlide::MonthlyArc => "monthly-arc",
        ReplayStorySlide::BiggestDay => "biggest-day",
        ReplayStorySlide::Rhythm => "rhythm",
        ReplayStorySlide::Consistency => "consistency",
        ReplayStorySlide::Persona => "persona",
        ReplayStorySlide::Finale => "finale",
    }
}

fn slide_menu_title(slide: ReplayStorySlide) -> &'static str {
    match slide {
        ReplayStorySlide::Cover => tr!("Cover"),
        ReplayStorySlide::Totals => tr!("Time listened"),
        ReplayStorySlide::FirstPlay => tr!("First spin"),
        ReplayStorySlide::TopSongs => tr!("Top songs"),
        ReplayStorySlide::TopArtists => tr!("Top artists"),
        ReplayStorySlide::TopAlbums => tr!("Top albums"),
        ReplayStorySlide::MonthlyArc => tr!("Month by month"),
        ReplayStorySlide::BiggestDay => tr!("Longest session"),
        ReplayStorySlide::Rhythm => tr!("Listening clock"),
        ReplayStorySlide::Consistency => tr!("Consistency"),
        ReplayStorySlide::Persona => tr!("Listener profile"),
        ReplayStorySlide::Finale => tr!("Replay summary"),
    }
}

fn format_grouped(n: u64) -> String {
    let raw = n.to_string();
    if raw.len() <= 3 {
        return raw;
    }
    let sep = if matches!(i18n::code(), "de" | "es" | "it" | "pt" | "tr") {
        '.'
    } else if matches!(i18n::code(), "fr" | "ru") {
        '\u{202F}'
    } else {
        ','
    };
    let mut out = String::with_capacity(raw.len() + raw.len() / 3);
    for (i, ch) in raw.chars().enumerate() {
        let rem = raw.len() - i;
        if i > 0 && rem.is_multiple_of(3) {
            out.push(sep);
        }
        out.push(ch);
    }
    out
}

fn short_minutes(minutes: u64) -> String {
    tr!("{} min", format_grouped(minutes))
}

fn format_percent(share: f64) -> String {
    tr!("{}%", (share * 100.0).round() as i64)
}

fn format_yoy_delta(change: f64) -> String {
    let percent = format!("{:+}", (change * 100.0).round() as i64);
    tr!("{}%", percent)
}

fn format_short_date(date: time::Date) -> String {
    let month = month_short_name(usize::from(date.month() as u8 - 1));
    format!("{} {}", date.day(), month).to_uppercase()
}

fn fallback_initial(title: &str) -> String {
    title
        .chars()
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_default()
}

fn totals_commentary(total_minutes: u64) -> &'static str {
    match total_minutes {
        30_000.. => tr!("Barely a quiet moment all year."),
        10_000.. => tr!("Headphones practically lived on."),
        2_000.. => tr!("Always something spinning."),
        _ => tr!("Short set, good taste."),
    }
}

fn opening_note(precision: OpeningPrecision) -> &'static str {
    match precision {
        OpeningPrecision::ExactDaySingleTrack => tr!("The very first track you put on."),
        OpeningPrecision::ExactDayTopTrack => tr!("Top of your queue on day one."),
        OpeningPrecision::FirstActiveDayMonthTop | OpeningPrecision::FirstActiveMonthTop => {
            tr!("Your soundtrack out of the gate.")
        }
    }
}

fn era_title(kind: &EraKind) -> String {
    match kind {
        EraKind::Artist(name) => name.clone(),
        EraKind::Phase(EraPhase::PeakSeason) => tr!("Peak season").to_owned(),
        EraKind::Phase(EraPhase::HeavyRotation) => tr!("Heavy rotation").to_owned(),
        EraKind::Phase(EraPhase::Exploration) => tr!("Exploration").to_owned(),
        EraKind::Phase(EraPhase::ChillPhase) => tr!("Chill phase").to_owned(),
    }
}

fn era_span(start_month: u8, end_month: u8) -> String {
    let start = month_short_name(usize::from(start_month.saturating_sub(1).min(11))).to_uppercase();
    if start_month == end_month {
        start
    } else {
        let end = month_short_name(usize::from(end_month.saturating_sub(1).min(11))).to_uppercase();
        format!("{start}–{end}")
    }
}

fn binge_scope_caption(scope: BingeTrackScope) -> &'static str {
    match scope {
        BingeTrackScope::ThatDay => tr!("Most played that day"),
        BingeTrackScope::ThatMonth => tr!("Most played that month"),
        BingeTrackScope::None => "",
    }
}

fn rhythm_headline(daypart: Daypart) -> &'static str {
    match daypart {
        Daypart::LateNight => tr!("After midnight."),
        Daypart::Morning => tr!("Morning soundtrack."),
        Daypart::Afternoon => tr!("Midday groove."),
        Daypart::Evening => tr!("Evening unwind."),
    }
}

fn persona_title(kind: PersonaKind) -> &'static str {
    match kind {
        PersonaKind::NightOwl => tr!("Midnight Listener"),
        PersonaKind::EarlyBird => tr!("Morning Listener"),
        PersonaKind::ObsessiveLooper => tr!("Loop Devotee"),
        PersonaKind::StreakKeeper => tr!("Daily Listener"),
        PersonaKind::DeepDiver => tr!("Deep-Cut Diver"),
        PersonaKind::AlbumDevotee => tr!("Album Listener"),
        PersonaKind::MarathonListener => tr!("Long-Play Listener"),
        PersonaKind::Explorer => tr!("Sound Explorer"),
        PersonaKind::Loyalist => tr!("True Fan"),
    }
}

fn persona_icon(icons: &Icons<'_>, kind: PersonaKind) -> SharedString {
    match kind {
        PersonaKind::NightOwl => icons.get_bedtime(),
        PersonaKind::EarlyBird => icons.get_sparkle(),
        PersonaKind::ObsessiveLooper => icons.get_repeat_one(),
        PersonaKind::StreakKeeper => icons.get_replay(),
        PersonaKind::DeepDiver => icons.get_radar(),
        PersonaKind::AlbumDevotee => icons.get_album(),
        PersonaKind::MarathonListener => icons.get_clock(),
        PersonaKind::Explorer => icons.get_explore(),
        PersonaKind::Loyalist => icons.get_thumb_up_filled(),
    }
}

fn persona_evidence_text(evidence: &PersonaEvidence) -> String {
    match evidence {
        PersonaEvidence::LateNightShare { percent, peak_hour } => tr!(
            "{0}% of your plays landed after dark, peaking around {1}.",
            percent,
            format_hour(usize::from(*peak_hour))
        ),
        PersonaEvidence::MorningShare { percent, peak_hour } => tr!(
            "{0}% of your listening started in the morning, peaking around {1}.",
            percent,
            format_hour(usize::from(*peak_hour))
        ),
        PersonaEvidence::TopSongReplay {
            title,
            plays,
            share_percent,
        } => tr!(
            "You played “{0}” {1} times, {2}% of your year.",
            title,
            plays,
            share_percent
        ),
        PersonaEvidence::LongestStreak { days, active_days } => tr!(
            "You held a {0}-day streak across {1} active days.",
            days,
            active_days
        ),
        PersonaEvidence::ArtistDepth {
            artist,
            songs,
            plays,
        } => tr!(
            "You explored {0} songs by {1} across {2} plays.",
            songs,
            artist,
            plays
        ),
        PersonaEvidence::TopAlbumShare {
            album,
            plays,
            share_percent,
        } => tr!(
            "“{0}” led your year with {1} plays, {2}% of your total.",
            album,
            plays,
            share_percent
        ),
        PersonaEvidence::DailyAverage {
            minutes_per_active_day,
            binge_minutes,
        } => tr!(
            "You averaged {0} minutes on active days, peaking at {1}.",
            minutes_per_active_day,
            short_minutes(*binge_minutes)
        ),
        PersonaEvidence::Variety {
            unique_songs,
            unique_artists,
        } => {
            if *unique_artists > 0 {
                tr!(
                    "You explored {0} songs across {1} artists.",
                    unique_songs,
                    unique_artists
                )
            } else {
                tr!("You explored {} different songs.", unique_songs)
            }
        }
        PersonaEvidence::TopArtistDominance {
            artist,
            share_percent,
            era_months,
        } => {
            if *era_months > 1 {
                tr!(
                    "{0} led {1} months and made up {2}% of your plays.",
                    artist,
                    era_months,
                    share_percent
                )
            } else {
                tr!(
                    "{0} made up {1}% of your listening this year.",
                    artist,
                    share_percent
                )
            }
        }
    }
}

fn slide_artwork_urls(slide: ReplayStorySlide, story: &ReplayYearStory) -> Vec<String> {
    let mut urls = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |url: Option<&str>| {
        if let Some(u) = url.filter(|u| !u.is_empty())
            && seen.insert(api::canonical_key(u))
        {
            urls.push(u.to_owned());
        }
    };
    match slide {
        ReplayStorySlide::Cover => {
            for u in story.collage_thumbnails.iter().take(16) {
                push(Some(u.as_str()));
            }
        }
        ReplayStorySlide::FirstPlay => {
            push(
                story
                    .opening_track
                    .as_ref()
                    .and_then(|o| o.thumbnail.as_deref()),
            );
        }
        ReplayStorySlide::TopSongs => {
            for s in story.top_songs.iter().take(LISTED) {
                push(s.thumbnail.as_deref());
            }
        }
        ReplayStorySlide::TopArtists => {
            for a in story.top_artists.iter().take(LISTED) {
                push(a.thumbnail.as_deref());
            }
        }
        ReplayStorySlide::TopAlbums => {
            for a in story.top_albums.iter().take(LISTED) {
                push(a.thumbnail.as_deref());
            }
        }
        ReplayStorySlide::MonthlyArc => {
            if let Some(idx) = story.busiest_month_index {
                push(
                    story
                        .months
                        .get(idx)
                        .and_then(|m| m.top_track.as_ref())
                        .and_then(|t| t.thumbnail.as_deref()),
                );
            }
        }
        ReplayStorySlide::BiggestDay => {
            push(
                story
                    .biggest_day
                    .as_ref()
                    .and_then(|b| b.top_track.as_ref())
                    .and_then(|t| t.thumbnail.as_deref()),
            );
        }
        ReplayStorySlide::Finale => {
            for u in story.finale_thumbnails.iter().take(LISTED) {
                push(Some(u.as_str()));
            }
        }
        ReplayStorySlide::Totals
        | ReplayStorySlide::Rhythm
        | ReplayStorySlide::Consistency
        | ReplayStorySlide::Persona => {}
    }
    push(StoryPalette::anchor_artwork_url(slide, story));
    urls
}

/// Checks whether month `month` (0..12) overlaps the longest streak week span.
fn month_overlaps_streak(
    month: usize,
    week_count: usize,
    streak_range: Option<(usize, usize)>,
) -> bool {
    let Some((lo, hi)) = streak_range else {
        return false;
    };
    if week_count == 0 {
        return false;
    }
    let start_week = ((month * week_count) as f64 / 12.0).floor() as usize;
    let end_week = ((((month + 1) * week_count) as f64 / 12.0).ceil() as usize)
        .saturating_sub(1)
        .max(start_week);
    lo <= end_week && hi >= start_week
}

/// Scans in-memory cached pages in priority order for validated artist portraits.
fn cached_artist_thumbnails_in(
    page_cache: &HashMap<Route, (Rc<Page>, crate::app::state::PageStamp)>,
    ids: &[String],
) -> HashMap<String, String> {
    if ids.is_empty() {
        return HashMap::new();
    }
    let mut found = HashMap::new();
    let mut remaining: HashSet<&str> = ids.iter().map(String::as_str).collect();
    let sources = [
        Route::LibraryArtists,
        Route::Library,
        Route::Home,
        Route::Explore,
    ];
    for route in sources {
        let Some((page, _)) = page_cache.get(&route) else {
            continue;
        };
        for section in &page.sections {
            let Section::Cards { cards, .. } = section else {
                continue;
            };
            for card in cards {
                if card.kind != CardKind::Artist || !remaining.contains(card.id.as_str()) {
                    continue;
                }
                if let Some(raw) = card.thumb.as_deref()
                    && let Some(valid) = api::allowed_portrait(raw)
                {
                    remaining.remove(card.id.as_str());
                    found.insert(card.id.clone(), valid);
                    if remaining.is_empty() {
                        return found;
                    }
                }
            }
        }
    }
    for id in remaining {
        if let Some((page, _)) = page_cache.get(&Route::Artist(id.to_owned()))
            && let Some(raw) = page.header.as_ref().and_then(|h| h.thumb.as_deref())
            && let Some(valid) = api::allowed_portrait(raw)
        {
            found.insert(id.to_owned(), valid);
        }
    }
    found
}

/// The index heard most, the earliest of a tie, and its minutes.
fn busiest(minutes: &[u64]) -> (usize, u64) {
    (minutes.iter().copied().enumerate()).fold(
        (0, 0),
        |best, (i, m)| if m > best.1 { (i, m) } else { best },
    )
}

fn month_name(month: u8) -> String {
    time::Month::try_from(month).map_or_else(|_| month.to_string(), |m| i18n::month(m).to_owned())
}

/// Puts `art` in row `i` while it still shows `title`, as a story
/// reopened may have been read afresh.
fn set_art(rows: &ModelRc<StoryRow>, i: usize, title: &str, art: Image) {
    if let Some(mut row) = rows.row_data(i).filter(|row| row.title == title) {
        row.art = art;
        rows.set_row_data(i, row);
    }
}

fn page(period: ReplayPeriod, today: time::Date, summary: Summary) -> Page {
    let Summary {
        minutes,
        plays,
        songs,
        artists,
        albums,
        partial,
        ..
    } = summary;
    let subtitle = if partial || plays > 0 {
        trn!("{n} minute listened", "{n} minutes listened", minutes)
    } else {
        tr!("Nothing played yet").to_owned()
    };
    let cards = |title: &str, cards: Vec<api::Card>| {
        (!cards.is_empty()).then(|| Section::Cards {
            title: title.to_owned(),
            cards,
            layout: CardLayout::Carousel,
        })
    };
    let songs = (!songs.is_empty()).then(|| Section::Tracks {
        title: tr!("Top songs").to_owned(),
        tracks: songs,
        mode: QueueMode::Section,
        numbered: false,
    });
    Page {
        header: Some(Header {
            label: tr!("Replay").to_owned(),
            title: title(period, today),
            subtitle,
            meta: if partial || plays == 0 {
                String::new()
            } else {
                api::plays(plays)
            },
            ..Default::default()
        }),
        sections: [
            songs,
            cards(tr!("Top artists"), artists),
            cards(tr!("Top albums"), albums),
        ]
        .into_iter()
        .flatten()
        .collect(),
        ..Default::default()
    }
}

impl App {
    /// Hands the plays counted here to Replay, so a read sees them.
    pub(in crate::app) fn flush_unsaved_replay(&self) {
        let plays = {
            let mut state = self.state.borrow_mut();
            if state.replay.is_empty() {
                return;
            }
            std::mem::take(&mut state.replay)
        };
        Replay::hand_over(plays);
    }

    /// Lets go of every play held here, as Replay's file is cleared or replaced.
    pub(in crate::app) fn forget_replay_state(&self) {
        self.replay_timer.stop();
        self.story_runtime.stop_timers();
        *self.story_runtime.session.borrow_mut() = None;
        clear_artist_replay_cache();
        let mut state = self.state.borrow_mut();
        state.replay = Default::default();
        state.replay_periods.clear();
        state.replay_story = None;
        state.replay_cache.clear();
        state.playback.listening.forget_replay();
    }

    pub(in crate::app) fn show_replay(self: &Rc<Self>, period: ReplayPeriod, generation: u64) {
        self.flush_unsaved_replay();
        let now = local_now();
        let today = now.date();
        let lang = i18n::code();
        let cached_year_story = match period {
            ReplayPeriod::Year(year) => self.state.borrow().replay_cache.cached_for_year(year),
            _ => None,
        };
        let read = self.rt.spawn_blocking(move || {
            let replay = Replay::load().map_err(|e| e.to_string())?;
            let empty = replay.is_empty();
            let summary = (!empty).then(|| replay.summary(period, TOP));
            let year = match period {
                ReplayPeriod::Year(year) if !empty => Some((year, replay.minutes_by_month(year))),
                _ => None,
            };
            let days = match period {
                ReplayPeriod::Month(month) if !empty => {
                    let mins = replay.minutes_by_day(month);
                    mins.iter().any(|&m| m > 0).then_some((month, mins))
                }
                _ => None,
            };
            let times = (!empty).then(|| replay.period_times(period, now));
            let story = match period {
                ReplayPeriod::Year(year) if !empty => {
                    let key = StoryCacheKey::new(
                        year,
                        replay.bulk_revision(),
                        replay.live_revision(),
                        today,
                        lang,
                    );
                    if let Some((cached_key, cached_story)) = cached_year_story
                        && cached_key == key
                    {
                        Some((key, cached_story))
                    } else {
                        let yoy = times.and_then(|t| t.change).map(|(c, _)| c);
                        replay.year_story(year, now, Some(yoy)).map(|s| (key, s))
                    }
                }
                _ => None,
            };
            let clock = times.map(|t| t.hours).filter(|h| h.iter().any(|&m| m > 0));
            // One busy day would only repeat the summary.
            let week = times
                .map(|t| t.week)
                .filter(|w| w.iter().filter(|&&m| m > 0).count() > 1);
            let milestones = if empty {
                Milestones::default()
            } else {
                replay.milestones(today, MILESTONE_SONGS)
            };
            api::Result::Ok(ReplayData {
                periods: replay_choices(period, &replay, today),
                summary,
                year,
                story,
                days,
                clock,
                week,
                change: times.and_then(|t| t.change),
                milestones,
            })
        });
        self.spawn(read, move |app, read| {
            if app.state.borrow().page_generation != generation {
                return;
            }
            let mut data = match read.map_err(|e| e.to_string()).flatten() {
                Ok(read) => read,
                Err(e) => {
                    log::warn!("could not read Replay: {e}");
                    app.ui().set_page_loading(false);
                    return app.show_error(tr!("Couldn't read Replay: {}", e).into());
                }
            };
            let empty = data.summary.is_none();
            let partial = data.summary.as_ref().is_some_and(|s| s.partial);
            let mut state = app.state.borrow_mut();
            state.replay_cache.skipped_artist_ids.clear();
            state.replay_periods = if empty {
                Vec::new()
            } else {
                std::mem::take(&mut data.periods)
            };
            if let Some((key, year_story)) = data.story.take() {
                state.replay_cache.store_story(key, year_story.clone());
                state.replay_story = Some(Story { story: year_story });
            } else {
                state.replay_story = None;
            }
            let banner_story = state.replay_story.as_ref().map(|s| {
                let subtitle = if s.story.total_minutes > 0 {
                    trn!(
                        "{n} minute listened",
                        "{n} minutes listened",
                        s.story.total_minutes
                    )
                } else {
                    api::plays(s.story.total_plays)
                };
                (s.story.year, subtitle)
            });
            drop(state);
            app.show_replay_periods(period);
            app.apply_replay_extras(empty, &data, banner_story);
            let shown = data
                .summary
                .map(|summary| page(period, today, summary))
                .unwrap_or_default();
            app.show_or_empty(Some(shown), "");
            if partial {
                app.rows().push(RowItem {
                    kind: RowKind::EmptyNote,
                    title: tr!(
                        "Top songs aren't kept this far back, so only time listened shows here."
                    )
                    .into(),
                    section: -1,
                    ..Default::default()
                });
            }
            app.rows().push(RowItem {
                kind: RowKind::ReplayStats,
                section: -1,
                ..Default::default()
            });
            app.resolve_replay_artist_art();
        });
    }

    fn apply_replay_extras(
        &self,
        empty: bool,
        data: &ReplayData,
        banner_story: Option<(i32, String)>,
    ) {
        let ui = self.ui();
        let extras = ui.global::<ReplayExtras>();
        extras.set_empty(empty);
        extras.set_empty_message(tr!("Play some music and your Replay builds here.").into());
        if let Some((year, subtitle)) = banner_story {
            extras.set_story_available(true);
            extras.set_story_year(year);
            extras.set_story_subtitle(subtitle.into());
        } else {
            extras.set_story_available(false);
            extras.set_story_year(0);
            extras.set_story_subtitle(SharedString::new());
        }

        let calendar = (data.days.as_ref()).and_then(|(month, mins)| calendar_grid(*month, mins));
        if let Some((cells, rows, peak, peak_mins)) = calendar {
            extras.set_has_calendar(true);
            extras.set_calendar_peak(peak.into());
            extras.set_calendar_peak_minutes(
                trn!("{n} minute listened", "{n} minutes listened", peak_mins).into(),
            );
            extras.set_days(ModelRc::new(VecModel::from(cells)));
            extras.set_calendar_rows(rows);
        } else {
            extras.set_has_calendar(false);
            extras.set_calendar_peak(SharedString::new());
            extras.set_calendar_peak_minutes(SharedString::new());
            extras.set_days(ModelRc::default());
            extras.set_calendar_rows(0);
        }

        if let Some((bars, peak, peak_mins)) = data.year.and_then(|(_, m)| month_bars(&m)) {
            extras.set_has_months(true);
            extras.set_months_peak(peak.into());
            extras.set_months_peak_minutes(
                trn!("{n} minute listened", "{n} minutes listened", peak_mins).into(),
            );
            extras.set_months(ModelRc::new(VecModel::from(bars)));
        } else {
            extras.set_has_months(false);
            extras.set_months_peak(SharedString::new());
            extras.set_months_peak_minutes(SharedString::new());
            extras.set_months(ModelRc::default());
        }

        if let Some((bars, peak, peak_mins)) = data.clock.and_then(|h| clock_bars(&h)) {
            extras.set_has_clock(true);
            extras.set_clock_peak(peak.into());
            extras.set_clock_peak_minutes(
                trn!("{n} minute listened", "{n} minutes listened", peak_mins).into(),
            );
            extras.set_clock_hours(ModelRc::new(VecModel::from(bars)));
        } else {
            extras.set_has_clock(false);
            extras.set_clock_peak(SharedString::new());
            extras.set_clock_peak_minutes(SharedString::new());
            extras.set_clock_hours(ModelRc::default());
        }

        if let Some((bars, peak, peak_mins)) = data.week.and_then(|w| week_bars(&w)) {
            extras.set_has_week(true);
            extras.set_week_peak(peak.into());
            extras.set_week_peak_minutes(
                trn!("{n} minute listened", "{n} minutes listened", peak_mins).into(),
            );
            extras.set_week_days(ModelRc::new(VecModel::from(bars)));
        } else {
            extras.set_has_week(false);
            extras.set_week_peak(SharedString::new());
            extras.set_week_peak_minutes(SharedString::new());
            extras.set_week_days(ModelRc::default());
        }

        let mut tiles = milestone_tiles(&data.milestones);
        tiles.extend(data.change.map(change_tile));
        extras.set_milestones(ModelRc::new(VecModel::from(tiles)));
    }

    /// The periods as pills, as last read, `shown` picked; none until read.
    pub(in crate::app) fn show_replay_periods(&self, shown: ReplayPeriod) {
        let today = local_now().date();
        let state = self.state.borrow();
        let periods = &state.replay_periods;
        let labels: Vec<SharedString> = periods.iter().map(|&p| title(p, today).into()).collect();
        let picked = periods.iter().position(|&p| p == shown);
        let ui = self.ui();
        let global = ui.global::<ApiGlobal>();
        global.set_page_filters(ModelRc::new(VecModel::from(labels)));
        global.set_page_filter(picked.map_or(-1, |i| i as i32));
    }

    pub(in crate::app) fn open_replay_range(&self) {
        let period = match self.state.borrow().route {
            Route::Replay(period) => period,
            _ => ReplayPeriod::AllTime,
        };
        let picker = RangePickerState::new_for(period, local_now().date());
        self.apply_replay_range(&picker);
        *self.replay_range.borrow_mut() = Some(picker);
        self.ui().global::<ReplayRange>().set_open(true);
    }

    fn apply_replay_range(&self, picker: &RangePickerState) {
        let (cells, rows) = range_calendar_grid(picker);
        let index = |i: Option<usize>| i.map_or(-1, |i| i as i32);
        let pickable = |d: &RangeDay| !d.blank && !d.disabled;
        let ui = self.ui();
        let range = ui.global::<ReplayRange>();
        range.set_first_day(index(cells.iter().position(pickable)));
        range.set_last_day(index(cells.iter().rposition(pickable)));
        range.set_edge_day(index(cells.iter().position(|d| d.edge)));
        range.set_from_label(format_range_date(picker.from).into());
        range.set_to_label(format_range_date(picker.through).into());
        range.set_picking(i32::from(picker.picking_to));
        range.set_month_title(
            tr!(
                "{0} {1}",
                month_name(picker.viewing.month),
                picker.viewing.year
            )
            .into(),
        );
        range.set_can_prev(picker.can_prev());
        range.set_can_next(picker.can_next());
        range.set_days(ModelRc::new(VecModel::from(cells)));
        range.set_rows(rows);
    }

    pub(in crate::app) fn set_replay_range_picking(&self, which: i32) {
        let next = which == 1;
        let mut slot = self.replay_range.borrow_mut();
        let Some(picker) = slot.as_mut() else {
            return;
        };
        if picker.picking_to == next {
            return;
        }
        picker.picking_to = next;
        drop(slot);
        self.ui()
            .global::<ReplayRange>()
            .set_picking(i32::from(next));
    }

    pub(in crate::app) fn step_replay_range_month(&self, delta: i32) {
        let mut slot = self.replay_range.borrow_mut();
        let Some(picker) = slot.as_mut() else {
            return;
        };
        let before = picker.viewing;
        picker.step_month(delta);
        if picker.viewing == before {
            return;
        }
        let snapshot = picker.clone();
        drop(slot);
        self.apply_replay_range(&snapshot);
    }

    pub(in crate::app) fn pick_replay_range_day(&self, day: i32) {
        let Ok(day) = u8::try_from(day) else {
            return;
        };
        let mut slot = self.replay_range.borrow_mut();
        let Some(picker) = slot.as_mut() else {
            return;
        };
        let before = (picker.from, picker.through, picker.picking_to);
        picker.pick_day(day);
        if (picker.from, picker.through, picker.picking_to) == before {
            return;
        }
        let snapshot = picker.clone();
        drop(slot);
        self.apply_replay_range(&snapshot);
    }

    pub(in crate::app) fn confirm_replay_range(self: &Rc<Self>) {
        let days = self
            .replay_range
            .borrow()
            .as_ref()
            .map(RangePickerState::days_range);
        self.close_replay_range();
        let Some(days) = days else {
            return;
        };
        let target = Route::Replay(ReplayPeriod::Days(days));
        if self.state.borrow().route == target {
            return;
        }
        // A scroll kept for the period left would land on the new one.
        self.state.borrow_mut().restore_scroll = None;
        self.navigate(target, false);
    }

    pub(in crate::app) fn close_replay_range(&self) {
        self.ui().global::<ReplayRange>().set_open(false);
    }

    /// Closes the picker and lets go of its cells now, not after the close animation.
    pub(in crate::app) fn dismiss_replay_range(&self) {
        self.close_replay_range();
        self.replay_range_closed();
    }

    pub(in crate::app) fn replay_range_closed(&self) {
        let ui = self.ui();
        let range = ui.global::<ReplayRange>();
        if !range.get_open() {
            *self.replay_range.borrow_mut() = None;
            range.set_from_label(SharedString::new());
            range.set_to_label(SharedString::new());
            range.set_month_title(SharedString::new());
            range.set_days(ModelRc::default());
            range.set_rows(0);
        }
    }

    /// Adds the artist's Replay below the page's sections once read.
    pub(in crate::app) fn load_artist_replay(
        self: &Rc<Self>,
        route: Route,
        artist_id: String,
        artist_name: String,
        generation: u64,
    ) {
        self.flush_unsaved_replay();
        let query_id = artist_id.clone();
        let query_name = artist_name.clone();
        let read = self.rt.spawn_blocking(move || {
            Replay::artist_stats(&query_id, &query_name, ARTIST_REPLAY_TOP).ok()
        });
        self.spawn(read, move |app, loaded| {
            let Ok(Some(found)) = loaded else {
                return;
            };
            let ui = app.ui();
            if ui.get_page_loading() || !ui.get_page_error().is_empty() {
                return;
            }
            let already_shown = app.rows().iter().any(|r| r.kind == RowKind::ArtistReplay);
            let new_rows = {
                let mut state = app.state.borrow_mut();
                if state.page_generation != generation
                    || state.route != route
                    || state.page.sections.is_empty()
                {
                    return;
                }
                store_artist_replay_cache(route, artist_id, artist_name, found.clone());
                let Some(found) = found.filter(|_| !already_shown) else {
                    return;
                };
                let mut page = std::mem::take(&mut state.page);
                let new_rows = append_artist_replay_to_page(
                    &mut page,
                    &found,
                    &state.downloads,
                    &state.episodes,
                    &state.page_selected,
                    |id| state.download_failed_contains(id),
                );
                state.page = page;
                new_rows
            };
            let rows = app.rows();
            for row in new_rows {
                rows.push(row);
            }
        });
    }

    /// Artist portraits already held in memory across Library/Home/Explore/Artist caches.
    fn cached_artist_thumbnails(&self, ids: &[String]) -> HashMap<String, String> {
        cached_artist_thumbnails_in(&self.state.borrow().page_cache, ids)
    }

    /// Retries skipped artist portrait lookups once connectivity returns.
    pub(in crate::app) fn clear_skipped_artist_thumbnails(self: &Rc<Self>) {
        let should_retry = {
            let mut state = self.state.borrow_mut();
            if state.replay_cache.skipped_artist_ids.is_empty() {
                false
            } else {
                state.replay_cache.skipped_artist_ids.clear();
                matches!(state.route, Route::Replay(_))
                    || self.ui().global::<ReplayStory>().get_open()
            }
        };
        if should_retry {
            self.resolve_replay_artist_art();
        }
    }

    /// Resolves missing top artist profile pictures from page cache, disk cache or lightweight reads.
    fn resolve_replay_artist_art(self: &Rc<Self>) {
        let (missing, page_gen, art_gen) = {
            let mut state = self.state.borrow_mut();
            let mut ids: Vec<String> = Vec::new();
            let mut seen = HashSet::new();
            let skip = &state.replay_cache.skipped_artist_ids;
            let confirmed = &state.replay_cache.confirmed_missing_artist_ids;

            if matches!(state.route, Route::Replay(_)) {
                for section in &state.page.sections {
                    let Section::Cards { cards, .. } = section else {
                        continue;
                    };
                    for card in cards {
                        if card.kind == CardKind::Artist
                            && card.thumb.is_none()
                            && !card.id.is_empty()
                            && !confirmed.contains(&card.id)
                            && !skip.contains(&card.id)
                            && seen.insert(card.id.clone())
                        {
                            ids.push(card.id.clone());
                        }
                    }
                }
            }
            if let Some(story) = state.replay_story.as_ref() {
                for artist in story.story.top_artists.iter().take(LISTED) {
                    if let Some(cid) = artist.channel_id.as_deref()
                        && !cid.is_empty()
                        && !confirmed.contains(cid)
                        && !skip.contains(cid)
                        && artist
                            .thumbnail
                            .as_deref()
                            .is_none_or(|u| api::allowed_portrait(u).is_none())
                        && seen.insert(cid.to_owned())
                    {
                        ids.push(cid.to_owned());
                    }
                }
            }
            if ids.is_empty() {
                return;
            }
            state.replay_cache.artist_art_gen = state.replay_cache.artist_art_gen.wrapping_add(1);
            (
                ids,
                state.page_generation,
                state.replay_cache.artist_art_gen,
            )
        };

        let cached = self.cached_artist_thumbnails(&missing);
        let still_missing: Vec<String> = missing
            .iter()
            .filter(|id| !cached.contains_key(id.as_str()))
            .cloned()
            .collect();

        if !cached.is_empty() {
            self.apply_resolved_artist_thumbnails(cached, page_gen);
        }
        if still_missing.is_empty() {
            return;
        }

        let api = self.api.clone();
        let allow_network = !network::offline();
        let queried = still_missing.clone();
        let fetch = async move { api.artist_thumbnails(&still_missing, allow_network).await };
        self.spawn(fetch, move |app, (found, confirmed_missing)| {
            let stale = {
                let mut state = app.state.borrow_mut();
                if state.replay_cache.artist_art_gen != art_gen {
                    true
                } else {
                    if !confirmed_missing.is_empty() {
                        state
                            .replay_cache
                            .confirmed_missing_artist_ids
                            .extend(confirmed_missing.iter().cloned());
                    }
                    for id in &queried {
                        if !found.contains_key(id) && !confirmed_missing.contains(id) {
                            state.replay_cache.skipped_artist_ids.insert(id.clone());
                        }
                    }
                    false
                }
            };
            if !stale && !found.is_empty() {
                app.apply_resolved_artist_thumbnails(found, page_gen);
            }
        });
    }

    /// Persists resolved portraits and patches Replay carousel cards and cached stories in place.
    fn apply_resolved_artist_thumbnails(
        self: &Rc<Self>,
        found: HashMap<String, String>,
        page_gen: u64,
    ) {
        let to_save = found.clone();
        self.rt.spawn_blocking(move || {
            if let Err(e) = Replay::save_artist_thumbnails(&to_save) {
                log::warn!("could not save Replay artist portraits: {e}");
            }
        });

        let patch_page = {
            let mut state = self.state.borrow_mut();
            state.replay_cache.patch_artist_thumbnails(&found);
            if let Some(active) = state.replay_story.as_mut() {
                active.story.applying_artist_thumbnails(&found);
            }
            let on_replay =
                state.page_generation == page_gen && matches!(state.route, Route::Replay(_));
            if on_replay {
                let page_mut = Rc::make_mut(&mut state.page);
                for section in &mut page_mut.sections {
                    let Section::Cards { cards, .. } = section else {
                        continue;
                    };
                    for card in cards {
                        if card.kind == CardKind::Artist
                            && card.thumb.is_none()
                            && let Some(url) = found.get(&card.id)
                        {
                            card.thumb = Some(url.clone());
                        }
                    }
                }
            }
            on_replay
        };

        if patch_page && !self.art_hidden.get() {
            let rows = self.rows();
            for row_idx in 0..rows.row_count() {
                let Some(row) = rows.row_data(row_idx) else {
                    continue;
                };
                if row.kind != RowKind::Carousel {
                    continue;
                }
                for card_idx in 0..row.cards.row_count() {
                    let Some(card) = row.cards.row_data(card_idx) else {
                        continue;
                    };
                    if card.kind != "artist" || card.art.size().width > 0 {
                        continue;
                    }
                    let Some(url) = found.get(card.id.as_str()).cloned() else {
                        continue;
                    };
                    let id = card.id.clone();
                    let still = move |app: &Rc<Self>| {
                        !app.art_hidden.get() && app.state.borrow().page_generation == page_gen
                    };
                    self.load_image_while(Some(url), images::CARD, still, move |app, image| {
                        if app.state.borrow().page_generation != page_gen {
                            return;
                        }
                        if let Some(row) = app.rows().row_data(row_idx)
                            && let Some(mut item) = row.cards.row_data(card_idx)
                            && item.id == id
                        {
                            item.art = image;
                            row.cards.set_row_data(card_idx, item);
                        }
                    });
                }
            }
        }

        // Also patch an open Replay Story session in place if any top artist gained a portrait.
        let mut story_updates = Vec::new();
        if let Some(session) = self.story_runtime.session.borrow_mut().as_mut()
            && session.story.applying_artist_thumbnails(&found)
        {
            for (i, artist) in session.story.top_artists.iter().take(LISTED).enumerate() {
                if let Some(cid) = artist.channel_id.as_deref()
                    && let Some(url) = found.get(cid)
                {
                    story_updates.push((session.generation, i, artist.name.clone(), url.clone()));
                }
            }
        }
        for (generation, i, name, url) in story_updates {
            self.load_story_art(generation, Some(url), move |story, art| {
                set_art(&story.get_artists(), i, &name, art);
            });
        }
    }

    /// Opens the redesigned 12-slide Replay Story from the current year's precomputed story.
    pub(in crate::app) fn open_replay_story(self: &Rc<Self>) {
        let story = {
            let state = self.state.borrow();
            let Some(Story { story }) = &state.replay_story else {
                return;
            };
            story.clone()
        };
        let slides = if story.available_slides.is_empty() {
            vec![ReplayStorySlide::Finale]
        } else {
            story.available_slides.clone()
        };
        let fallback_accent = Rgb::from_color(self.ui().global::<Theme>().get_accent());
        let cover_len = story.collage_thumbnails.len().min(16);
        let generation = self.story_runtime.generation.get() + 1;
        self.story_runtime.generation.set(generation);

        self.story_runtime.stop_timers();
        let soundtrack_tracks = story.soundtrack_tracks.clone();
        *self.story_runtime.session.borrow_mut() = Some(StorySession {
            generation,
            story: story.clone(),
            slides: slides.clone(),
            page: 0,
            elapsed_secs: 0.0,
            last_tick: None,
            paused: false,
            held: false,
            hidden_paused: false,
            exporting: false,
            fallback_accent,
            palette_cache: StoryPaletteCache::default(),
            cover_art: vec![None; cover_len],
        });

        self.populate_story_static(&story, &slides);
        let _ = self.begin_story_soundtrack(soundtrack_tracks);
        self.sync_story_soundtrack_ui();
        self.apply_story_page(0);
        self.ui().global::<ReplayStory>().set_open(true);
        self.resolve_replay_artist_art();
    }

    /// Syncs soundtrack active & muted state into the story's top-bar mute button.
    pub(in crate::app) fn sync_story_soundtrack_ui(&self) {
        let ui = self.ui();
        let story = ui.global::<ReplayStory>();
        story.set_soundtrack_available(self.story_soundtrack_active());
        story.set_soundtrack_muted(self.story_soundtrack_muted());
    }

    /// Populates all per-year slide data onto `ReplayStory` once on open.
    fn populate_story_static(&self, story: &ReplayYearStory, slides: &[ReplayStorySlide]) {
        let ui = self.ui();
        let icons = ui.global::<Icons>();
        let ui_story = ui.global::<ReplayStory>();

        ui_story.set_year(story.year);
        ui_story.set_pages(ModelRc::new(VecModel::from(
            slides
                .iter()
                .map(|&s| SharedString::from(slide_id(s)))
                .collect::<Vec<_>>(),
        )));
        ui_story.set_chapter_titles(ModelRc::new(VecModel::from(
            slides
                .iter()
                .map(|&s| SharedString::from(slide_menu_title(s)))
                .collect::<Vec<_>>(),
        )));
        ui_story.set_paused(false);
        ui_story.set_chrome_dimmed(false);
        ui_story.set_exporting(false);

        // Slide 2: Totals.
        ui_story.set_totals_commentary(totals_commentary(story.total_minutes).into());
        ui_story.set_totals_minutes_text(format_grouped(story.total_minutes).into());
        ui_story.set_totals_minutes_unit(trn!("minute", "minutes", story.total_minutes).into());
        let mut metrics = Vec::with_capacity(4);
        if story.total_minutes >= 2_880 {
            metrics.push(StoryMetric {
                icon: icons.get_clock(),
                value: i18n::decimal(format!("{:.1}", story.total_days)).into(),
                label: tr!("Days").into(),
            });
        } else if story.rounded_hours > 0 {
            metrics.push(StoryMetric {
                icon: icons.get_clock(),
                value: format_grouped(story.rounded_hours).into(),
                label: tr!("Hours").into(),
            });
        }
        metrics.push(StoryMetric {
            icon: icons.get_play(),
            value: format_grouped(story.total_plays).into(),
            label: tr!("Plays").into(),
        });
        if story.unique_songs > 0 {
            metrics.push(StoryMetric {
                icon: icons.get_note(),
                value: format_grouped(story.unique_songs as u64).into(),
                label: tr!("Songs").into(),
            });
        }
        if story.unique_artists > 0 {
            metrics.push(StoryMetric {
                icon: icons.get_account(),
                value: format_grouped(story.unique_artists as u64).into(),
                label: tr!("Artists").into(),
            });
        }
        ui_story.set_totals_metrics(ModelRc::new(VecModel::from(metrics)));
        if let Some(yoy) = story.year_over_year {
            let delta = format_yoy_delta(yoy.change);
            ui_story.set_totals_yoy(tr!("{0} vs {1}", delta, story.year - 1).into());
            ui_story.set_totals_yoy_negative(yoy.change < 0.0);
        } else {
            ui_story.set_totals_yoy(SharedString::new());
            ui_story.set_totals_yoy_negative(false);
        }

        // Slide 3: First play.
        if let Some(opening) = story.opening_track.as_ref() {
            let date_stamp = if let Some(d) = opening.date
                && opening.precision != OpeningPrecision::FirstActiveMonthTop
            {
                format_short_date(d)
            } else {
                month_name(opening.month).to_uppercase()
            };
            ui_story.set_first_play_date(date_stamp.into());
            ui_story.set_first_play_title(opening.track.title.as_str().into());
            ui_story.set_first_play_artist(opening.track.artist_names().into());
            ui_story.set_first_play_note(opening_note(opening.precision).into());
            ui_story.set_first_play_initial(fallback_initial(&opening.track.title).into());
        } else {
            ui_story.set_first_play_date(SharedString::new());
            ui_story.set_first_play_title(SharedString::new());
            ui_story.set_first_play_artist(SharedString::new());
            ui_story.set_first_play_note(SharedString::new());
            ui_story.set_first_play_initial(SharedString::new());
        }
        ui_story.set_cover(Image::default());

        // Slide 4: Top songs.
        let top_song_plays = story.top_songs.first().map_or(1, |s| s.plays.max(1));
        ui_story.set_songs(ModelRc::new(VecModel::from(
            story
                .top_songs
                .iter()
                .take(LISTED)
                .map(|s| StoryRow {
                    title: s.track.title.as_str().into(),
                    subtitle: s.track.artist_names().into(),
                    art: Image::default(),
                })
                .collect::<Vec<_>>(),
        )));
        ui_story.set_song_plays(ModelRc::new(VecModel::from(
            story
                .top_songs
                .iter()
                .take(LISTED)
                .map(|s| SharedString::from(api::plays(u64::from(s.plays))))
                .collect::<Vec<_>>(),
        )));
        ui_story.set_song_minutes(ModelRc::new(VecModel::from(
            story
                .top_songs
                .iter()
                .take(LISTED)
                .map(|s| {
                    if s.minutes > 0 {
                        short_minutes(s.minutes).into()
                    } else {
                        SharedString::new()
                    }
                })
                .collect::<Vec<_>>(),
        )));
        ui_story.set_song_shares(ModelRc::new(VecModel::from(
            story
                .top_songs
                .iter()
                .take(LISTED)
                .map(|s| (s.plays as f32 / top_song_plays as f32).clamp(0.08, 1.0))
                .collect::<Vec<_>>(),
        )));
        ui_story.set_song_initials(ModelRc::new(VecModel::from(
            story
                .top_songs
                .iter()
                .take(LISTED)
                .map(|s| SharedString::from(fallback_initial(&s.track.title)))
                .collect::<Vec<_>>(),
        )));

        // Slide 5: Top artists.
        ui_story.set_artists(ModelRc::new(VecModel::from(
            story
                .top_artists
                .iter()
                .take(LISTED)
                .map(|a| StoryRow {
                    title: a.name.as_str().into(),
                    subtitle: api::plays(u64::from(a.plays)).into(),
                    art: Image::default(),
                })
                .collect::<Vec<_>>(),
        )));
        ui_story.set_artist_minutes(ModelRc::new(VecModel::from(
            story
                .top_artists
                .iter()
                .take(LISTED)
                .map(|a| {
                    if a.minutes > 0 {
                        short_minutes(a.minutes).into()
                    } else {
                        SharedString::new()
                    }
                })
                .collect::<Vec<_>>(),
        )));
        ui_story.set_artist_initials(ModelRc::new(VecModel::from(
            story
                .top_artists
                .iter()
                .take(LISTED)
                .map(|a| SharedString::from(fallback_initial(&a.name)))
                .collect::<Vec<_>>(),
        )));

        // Slide 6: Top albums.
        ui_story.set_albums(ModelRc::new(VecModel::from(
            story
                .top_albums
                .iter()
                .take(LISTED)
                .map(|a| StoryRow {
                    title: a.name.as_str().into(),
                    subtitle: a.artist_name.as_str().into(),
                    art: Image::default(),
                })
                .collect::<Vec<_>>(),
        )));
        ui_story.set_album_plays(ModelRc::new(VecModel::from(
            story
                .top_albums
                .iter()
                .take(LISTED)
                .map(|a| SharedString::from(api::plays(u64::from(a.plays))))
                .collect::<Vec<_>>(),
        )));
        ui_story.set_album_minutes(ModelRc::new(VecModel::from(
            story
                .top_albums
                .iter()
                .take(LISTED)
                .map(|a| {
                    if a.minutes > 0 {
                        short_minutes(a.minutes).into()
                    } else {
                        SharedString::new()
                    }
                })
                .collect::<Vec<_>>(),
        )));
        ui_story.set_album_songs(ModelRc::new(VecModel::from(
            story
                .top_albums
                .iter()
                .take(LISTED)
                .map(|a| {
                    if a.unique_songs > 1 {
                        trn!("{n} song", "{n} songs", a.unique_songs as u64).into()
                    } else {
                        SharedString::new()
                    }
                })
                .collect::<Vec<_>>(),
        )));
        ui_story.set_album_initials(ModelRc::new(VecModel::from(
            story
                .top_albums
                .iter()
                .take(LISTED)
                .map(|a| SharedString::from(fallback_initial(&a.name)))
                .collect::<Vec<_>>(),
        )));

        // Slide 7: Monthly arc.
        let best_idx = story.busiest_month_index.unwrap_or(0).min(11);
        let best_month = &story.months[best_idx];
        ui_story.set_best_month(best_idx as i32);
        ui_story.set_best_name(month_name((best_idx + 1) as u8).into());
        ui_story.set_best_minutes(tr!("Peak month · {}", short_minutes(best_month.minutes)).into());
        if let Some(track) = best_month.top_track.as_ref() {
            ui_story.set_month_peak_song(track.track.title.as_str().into());
            ui_story.set_month_peak_initial(fallback_initial(&track.track.title).into());
        } else {
            ui_story.set_month_peak_song(SharedString::new());
            ui_story.set_month_peak_initial(SharedString::new());
        }
        ui_story.set_month_peak_art(Image::default());
        ui_story.set_month_active(ModelRc::new(VecModel::from(
            story
                .months
                .iter()
                .map(|m| m.minutes > 0)
                .collect::<Vec<_>>(),
        )));
        let ramp = StoryPalette::ramp_for(ReplayStorySlide::MonthlyArc);
        ui_story.set_eras(ModelRc::new(VecModel::from(
            story
                .eras
                .iter()
                .take(4)
                .map(|e| StoryEra {
                    span: era_span(e.start_month, e.end_month).into(),
                    title: era_title(&e.kind).into(),
                    tint: ramp[e.id % ramp.len()].to_color(),
                })
                .collect::<Vec<_>>(),
        )));

        // Slide 8: Biggest day.
        if let Some(binge) = story.biggest_day.as_ref() {
            ui_story.set_binge_date(format_short_date(binge.date).into());
            ui_story.set_binge_minutes_text(format_grouped(binge.minutes).into());
            ui_story.set_binge_minutes_unit(
                trn!("minute in one day", "minutes in one day", binge.minutes).into(),
            );
            let hours = if binge.minutes >= 60 {
                tr!(
                    "{} hr",
                    i18n::decimal(format!("{:.1}", binge.minutes as f64 / 60.0))
                )
            } else {
                String::new()
            };
            ui_story.set_binge_hours(hours.into());
            ui_story.set_binge_plays(
                binge
                    .plays
                    .filter(|&p| p > 0)
                    .map(|p| api::plays(u64::from(p)))
                    .unwrap_or_default()
                    .into(),
            );
            ui_story.set_binge_scope(binge_scope_caption(binge.track_scope).into());
            if let Some(track) = binge.top_track.as_ref() {
                ui_story.set_binge_song_title(track.track.title.as_str().into());
                ui_story.set_binge_song_artist(track.track.artist_names().into());
                ui_story.set_binge_song_initial(fallback_initial(&track.track.title).into());
            } else {
                ui_story.set_binge_song_title(SharedString::new());
                ui_story.set_binge_song_artist(SharedString::new());
                ui_story.set_binge_song_initial(SharedString::new());
            }
        } else {
            ui_story.set_binge_date(SharedString::new());
            ui_story.set_binge_minutes_text(SharedString::new());
            ui_story.set_binge_minutes_unit(SharedString::new());
            ui_story.set_binge_hours(SharedString::new());
            ui_story.set_binge_plays(SharedString::new());
            ui_story.set_binge_scope(SharedString::new());
            ui_story.set_binge_song_title(SharedString::new());
            ui_story.set_binge_song_artist(SharedString::new());
            ui_story.set_binge_song_initial(SharedString::new());
        }
        ui_story.set_binge_song_art(Image::default());

        // Slide 9: Rhythm.
        if let Some(rhythm) = story.rhythm.as_ref() {
            ui_story.set_rhythm_headline(rhythm_headline(rhythm.dominant_daypart).into());
            ui_story.set_rhythm_peak_hour(format_hour(usize::from(rhythm.peak_hour)).into());
            ui_story.set_rhythm_peak_index(i32::from(rhythm.peak_hour));
            let entries = [
                (
                    Daypart::LateNight,
                    tr!("Late night"),
                    rhythm.daypart_shares.late_night,
                ),
                (
                    Daypart::Morning,
                    tr!("Morning"),
                    rhythm.daypart_shares.morning,
                ),
                (
                    Daypart::Afternoon,
                    tr!("Afternoon"),
                    rhythm.daypart_shares.afternoon,
                ),
                (
                    Daypart::Evening,
                    tr!("Evening"),
                    rhythm.daypart_shares.evening,
                ),
            ];
            ui_story.set_dayparts(ModelRc::new(VecModel::from(
                entries
                    .into_iter()
                    .zip(StoryPalette::ramp_for(ReplayStorySlide::Rhythm))
                    .map(|((dp, label, share), tint)| StoryDaypart {
                        label: label.into(),
                        percent: format_percent(share).into(),
                        tint: tint.to_color(),
                        dominant: dp == rhythm.dominant_daypart,
                    })
                    .collect::<Vec<_>>(),
            )));
        } else {
            ui_story.set_rhythm_headline(SharedString::new());
            ui_story.set_rhythm_peak_hour(SharedString::new());
            ui_story.set_rhythm_peak_index(-1);
            ui_story.set_dayparts(ModelRc::default());
        }

        // Slide 10: Consistency.
        if let Some(c) = story.consistency.as_ref() {
            let weekday_name = i18n::weekday(time::Weekday::Monday.nth_next(c.best_weekday));
            let has_streak = c.longest_streak >= 2;
            let streak_range = c.streak_week_range.as_ref().map(|r| (*r.start(), *r.end()));
            ui_story.set_active_days_text(format_grouped(u64::from(c.active_days)).into());
            ui_story.set_active_days_unit(
                trn!("active day", "active days", u64::from(c.active_days)).into(),
            );
            ui_story.set_elapsed_days_text(tr!("of {}", c.elapsed_days).into());
            ui_story.set_has_streak(has_streak);
            ui_story.set_streak_text(format_grouped(u64::from(c.longest_streak)).into());
            ui_story.set_streak_unit(tr!("day streak").into());
            ui_story.set_best_weekday(weekday_name.into());
            let footer = if has_streak {
                tr!("Top weekday: {}", weekday_name)
            } else if c.elapsed_days > 0 {
                let share = f64::from(c.active_days) / f64::from(c.elapsed_days);
                tr!("Active {} of the year", format_percent(share))
            } else {
                String::new()
            };
            ui_story.set_consistency_footer(footer.into());
            ui_story.set_streak_months(ModelRc::new(VecModel::from(
                (0..12)
                    .map(|m| month_overlaps_streak(m, c.weekly_intensity.len(), streak_range))
                    .collect::<Vec<_>>(),
            )));
        } else {
            ui_story.set_active_days_text(SharedString::new());
            ui_story.set_active_days_unit(SharedString::new());
            ui_story.set_elapsed_days_text(SharedString::new());
            ui_story.set_has_streak(false);
            ui_story.set_streak_text(SharedString::new());
            ui_story.set_streak_unit(SharedString::new());
            ui_story.set_best_weekday(SharedString::new());
            ui_story.set_consistency_footer(SharedString::new());
            ui_story.set_streak_months(ModelRc::default());
        }

        // Slide 11: Persona.
        if let Some(persona) = story.persona.as_ref() {
            ui_story.set_persona_icon(persona_icon(&icons, persona.primary.kind));
            ui_story.set_persona_title(persona_title(persona.primary.kind).into());
            ui_story.set_persona_evidence(persona_evidence_text(&persona.primary.evidence).into());
            ui_story.set_persona_traits(ModelRc::new(VecModel::from(
                persona
                    .secondary
                    .iter()
                    .take(2)
                    .zip(StoryPalette::ramp_for(ReplayStorySlide::Persona))
                    .map(|(t, tint)| StoryTrait {
                        icon: persona_icon(&icons, t.kind),
                        title: persona_title(t.kind).into(),
                        evidence: persona_evidence_text(&t.evidence).into(),
                        tint: tint.to_color(),
                    })
                    .collect::<Vec<_>>(),
            )));
        } else {
            ui_story.set_persona_icon(SharedString::new());
            ui_story.set_persona_title(SharedString::new());
            ui_story.set_persona_evidence(SharedString::new());
            ui_story.set_persona_traits(ModelRc::default());
        }

        // Slide 12: Finale.
        let finale_count = story.finale_thumbnails.len().min(LISTED);
        ui_story.set_finale_art(ModelRc::new(VecModel::from(vec![
            Image::default();
            finale_count
        ])));
        let mut title_by_key: HashMap<String, &str> = HashMap::new();
        for s in &story.top_songs {
            if let Some(u) = s.thumbnail.as_deref() {
                title_by_key
                    .entry(api::canonical_key(u))
                    .or_insert(&s.track.title);
            }
        }
        for a in &story.top_albums {
            if let Some(u) = a.thumbnail.as_deref() {
                title_by_key.entry(api::canonical_key(u)).or_insert(&a.name);
            }
        }
        ui_story.set_finale_initials(ModelRc::new(VecModel::from(
            story
                .finale_thumbnails
                .iter()
                .take(LISTED)
                .map(|u| {
                    title_by_key
                        .get(&api::canonical_key(u))
                        .map_or_else(SharedString::new, |t| fallback_initial(t).into())
                })
                .collect::<Vec<_>>(),
        )));
        if let Some(persona) = story.persona.as_ref() {
            ui_story.set_finale_persona_icon(persona_icon(&icons, persona.primary.kind));
            ui_story.set_finale_persona_title(persona_title(persona.primary.kind).into());
            ui_story.set_finale_catalogue(SharedString::new());
        } else {
            ui_story.set_finale_persona_icon(SharedString::new());
            ui_story.set_finale_persona_title(SharedString::new());
            let cat = if story.unique_artists > 0 && story.unique_songs > 0 {
                tr!(
                    "{0} artists · {1} songs",
                    story.unique_artists,
                    story.unique_songs
                )
            } else if story.unique_songs > 0 {
                trn!("{n} song", "{n} songs", story.unique_songs as u64)
            } else if story.total_plays > 0 {
                api::plays(story.total_plays)
            } else {
                short_minutes(story.total_minutes)
            };
            ui_story.set_finale_catalogue(cat.into());
        }
        if let Some(top_song) = story.top_songs.first() {
            ui_story.set_finale_top_song(top_song.track.title.as_str().into());
            ui_story.set_finale_top_song_artist(top_song.track.artist_names().into());
        } else {
            ui_story.set_finale_top_song(SharedString::new());
            ui_story.set_finale_top_song_artist(SharedString::new());
        }
        if let Some(top_artist) = story.top_artists.first() {
            ui_story.set_finale_top_artist(top_artist.name.as_str().into());
            let meta = if top_artist.minutes > 0 {
                short_minutes(top_artist.minutes)
            } else {
                api::plays(u64::from(top_artist.plays))
            };
            ui_story.set_finale_top_artist_meta(meta.into());
        } else {
            ui_story.set_finale_top_artist(SharedString::new());
            ui_story.set_finale_top_artist_meta(SharedString::new());
        }
        let mut f_metrics = Vec::with_capacity(3);
        if story.total_minutes > 0 {
            f_metrics.push(StoryMetric {
                icon: SharedString::new(),
                value: format_grouped(story.total_minutes).into(),
                label: tr!("Minutes").into(),
            });
        }
        if story.total_plays > 0 {
            f_metrics.push(StoryMetric {
                icon: SharedString::new(),
                value: format_grouped(story.total_plays).into(),
                label: tr!("Plays").into(),
            });
        }
        if story.unique_artists > 0 {
            f_metrics.push(StoryMetric {
                icon: SharedString::new(),
                value: format_grouped(story.unique_artists as u64).into(),
                label: tr!("Artists").into(),
            });
        } else if let Some(c) = story.consistency.as_ref()
            && c.active_days > 0
        {
            f_metrics.push(StoryMetric {
                icon: SharedString::new(),
                value: format_grouped(u64::from(c.active_days)).into(),
                label: tr!("Active days").into(),
            });
        } else if story.unique_songs > 0 {
            f_metrics.push(StoryMetric {
                icon: SharedString::new(),
                value: format_grouped(story.unique_songs as u64).into(),
                label: tr!("Songs").into(),
            });
        }
        ui_story.set_finale_metrics(ModelRc::new(VecModel::from(f_metrics)));
    }

    fn apply_story_page(self: &Rc<Self>, index: usize) {
        let (slide, page, generation, palette, anchor_url) = {
            let mut guard = self.story_runtime.session.borrow_mut();
            // Held while a card renders, so the picked save path gets this slide's picture.
            let Some(session) = guard.as_mut().filter(|s| !s.exporting) else {
                return;
            };
            let clamped = index.min(session.slides.len().saturating_sub(1));
            session.page = clamped;
            session.elapsed_secs = 0.0;
            session.last_tick = None;
            let slide = session.active_slide();
            let palette =
                session
                    .palette_cache
                    .palette(slide, &session.story, session.fallback_accent);
            let anchor = StoryPalette::anchor_artwork_url(slide, &session.story).map(str::to_owned);
            (slide, clamped, session.generation, palette, anchor)
        };

        let ui = self.ui();
        let ui_story = ui.global::<ReplayStory>();
        ui_story.set_page(page as i32);
        ui_story.set_progress(if slide == ReplayStorySlide::Finale {
            1.0
        } else {
            0.0
        });
        self.apply_story_palette_and_visuals(&ui_story, slide, &palette);
        self.sync_story_timer();
        self.load_active_story_slide_art(generation, slide, anchor_url);
        self.schedule_story_lookahead(generation, page);
    }

    fn apply_story_palette_and_visuals(
        &self,
        ui_story: &ReplayStory<'_>,
        slide: ReplayStorySlide,
        palette: &StoryPalette,
    ) {
        ui_story.set_is_light_chrome(palette.is_light_chrome);
        ui_story.set_accent(palette.accent_color());
        ui_story.set_secondary_accent(palette.secondary_accent_color());
        ui_story.set_text_colour(palette.text_color());
        ui_story.set_text_secondary(palette.text_secondary_color());
        ui_story.set_hairline(palette.hairline_color());
        ui_story.set_card_surface(palette.card_surface_color());

        let guard = self.story_runtime.session.borrow();
        let Some(session) = guard.as_ref() else {
            return;
        };
        let (backdrop, chart) =
            render_slide_visuals(slide, &session.story, palette, &session.cover_art, false);
        ui_story.set_backdrop(Image::from_rgba8(backdrop));
        ui_story.set_chart_image(chart_image(chart));
    }

    /// Redraws `slide`'s palette and visuals if it is still the one showing.
    fn refresh_story_visuals(&self, slide: ReplayStorySlide) {
        let palette = {
            let mut guard = self.story_runtime.session.borrow_mut();
            let Some(session) = guard.as_mut().filter(|s| s.active_slide() == slide) else {
                return;
            };
            session
                .palette_cache
                .palette(slide, &session.story, session.fallback_accent)
        };
        let ui = self.ui();
        self.apply_story_palette_and_visuals(&ui.global::<ReplayStory>(), slide, &palette);
    }

    /// Loads active slide artwork at the single budgeted `images::CARD` tier and warms its palette.
    fn load_active_story_slide_art(
        self: &Rc<Self>,
        generation: u64,
        slide: ReplayStorySlide,
        anchor_url: Option<String>,
    ) {
        if self.art_hidden.get() {
            return;
        }
        let guard = self.story_runtime.session.borrow();
        let Some(session) = guard.as_ref().filter(|s| s.generation == generation) else {
            return;
        };
        let story = &session.story;
        match slide {
            ReplayStorySlide::Cover => {
                drop(guard);
                self.load_story_cover_mosaic_tiles(generation);
            }
            ReplayStorySlide::FirstPlay => {
                let url = story
                    .opening_track
                    .as_ref()
                    .and_then(|o| o.thumbnail.clone());
                drop(guard);
                self.load_story_art(generation, url, |story, image| {
                    story.set_cover(image);
                });
            }
            ReplayStorySlide::TopSongs => {
                let rows: Vec<(usize, String, Option<String>)> = story
                    .top_songs
                    .iter()
                    .take(LISTED)
                    .enumerate()
                    .map(|(i, s)| (i, s.track.title.clone(), s.thumbnail.clone()))
                    .collect();
                drop(guard);
                for (i, title, url) in rows {
                    self.load_story_art(generation, url, move |story, art| {
                        if i == 0 {
                            story.set_cover(art.clone());
                        }
                        set_art(&story.get_songs(), i, &title, art);
                    });
                }
            }
            ReplayStorySlide::TopArtists => {
                let rows: Vec<(usize, String, Option<String>)> = story
                    .top_artists
                    .iter()
                    .take(LISTED)
                    .enumerate()
                    .map(|(i, a)| (i, a.name.clone(), a.thumbnail.clone()))
                    .collect();
                drop(guard);
                for (i, name, url) in rows {
                    self.load_story_art(generation, url, move |story, art| {
                        set_art(&story.get_artists(), i, &name, art);
                    });
                }
            }
            ReplayStorySlide::TopAlbums => {
                let rows: Vec<(usize, String, Option<String>)> = story
                    .top_albums
                    .iter()
                    .take(LISTED)
                    .enumerate()
                    .map(|(i, a)| (i, a.name.clone(), a.thumbnail.clone()))
                    .collect();
                drop(guard);
                for (i, name, url) in rows {
                    self.load_story_art(generation, url, move |story, art| {
                        set_art(&story.get_albums(), i, &name, art);
                    });
                }
            }
            ReplayStorySlide::MonthlyArc => {
                let url = story
                    .busiest_month_index
                    .and_then(|i| story.months.get(i))
                    .and_then(|m| m.top_track.as_ref())
                    .and_then(|t| t.thumbnail.clone());
                drop(guard);
                self.load_story_art(generation, url, |story, art| {
                    story.set_month_peak_art(art);
                });
            }
            ReplayStorySlide::BiggestDay => {
                let url = story
                    .biggest_day
                    .as_ref()
                    .and_then(|b| b.top_track.as_ref())
                    .and_then(|t| t.thumbnail.clone());
                drop(guard);
                self.load_story_art(generation, url, |story, art| {
                    story.set_binge_song_art(art);
                });
            }
            ReplayStorySlide::Finale => {
                let urls: Vec<(usize, String)> = story
                    .finale_thumbnails
                    .iter()
                    .take(LISTED)
                    .enumerate()
                    .map(|(i, u)| (i, u.clone()))
                    .collect();
                drop(guard);
                for (i, url) in urls {
                    self.load_story_art(generation, Some(url), move |story, art| {
                        let model = story.get_finale_art();
                        if i < model.row_count() {
                            model.set_row_data(i, art);
                        }
                    });
                }
            }
            ReplayStorySlide::Totals
            | ReplayStorySlide::Rhythm
            | ReplayStorySlide::Consistency
            | ReplayStorySlide::Persona => {
                drop(guard);
            }
        }

        if let Some(url) = anchor_url {
            self.warm_story_palette(generation, slide, url);
        }
    }

    fn load_story_cover_mosaic_tiles(self: &Rc<Self>, generation: u64) {
        let urls: Vec<(usize, String)> = {
            let guard = self.story_runtime.session.borrow();
            let Some(session) = guard.as_ref().filter(|s| s.generation == generation) else {
                return;
            };
            session
                .story
                .collage_thumbnails
                .iter()
                .take(16)
                .enumerate()
                .filter(|(i, _)| session.cover_art.get(*i).is_none_or(Option::is_none))
                .map(|(i, u)| (i, u.clone()))
                .collect()
        };
        for (i, url) in urls {
            let open = move |app: &Rc<Self>| {
                !app.art_hidden.get()
                    && app
                        .story_runtime
                        .session
                        .borrow()
                        .as_ref()
                        .is_some_and(|s| s.generation == generation)
            };
            self.load_image_while(Some(url), images::CARD, open, move |app, image| {
                let Some(rgba) = image.to_rgba8_premultiplied() else {
                    return;
                };
                let showing = {
                    let mut guard = app.story_runtime.session.borrow_mut();
                    let Some(session) = guard.as_mut().filter(|s| s.generation == generation)
                    else {
                        return;
                    };
                    if let Some(slot) = session.cover_art.get_mut(i) {
                        *slot = Some(rgba);
                    }
                    session.active_slide() == ReplayStorySlide::Cover
                };
                // Cached tiles land in one go, so the mosaic is drawn once after them.
                let timer = &app.story_runtime.cover_timer;
                if showing && !timer.running() {
                    app.after(timer, Duration::ZERO, |app| {
                        app.refresh_story_visuals(ReplayStorySlide::Cover);
                    });
                }
            });
        }
    }

    fn warm_story_palette(self: &Rc<Self>, generation: u64, slide: ReplayStorySlide, url: String) {
        let already = self
            .story_runtime
            .session
            .borrow()
            .as_ref()
            .is_some_and(|s| s.generation == generation && s.palette_cache.contains(&url));
        if already {
            return;
        }
        let open = move |app: &Rc<Self>| {
            !app.art_hidden.get()
                && app
                    .story_runtime
                    .session
                    .borrow()
                    .as_ref()
                    .is_some_and(|s| s.generation == generation)
        };
        self.load_image_while(Some(url.clone()), images::CARD, open, move |app, image| {
            let Some(rgba) = image.to_rgba8_premultiplied() else {
                return;
            };
            let work = app
                .rt
                .spawn_blocking(move || extract_vivid_from_rgba(&rgba));
            app.spawn(work, move |app, res| {
                let Ok(vivid) = res else {
                    return;
                };
                let changed = app
                    .story_runtime
                    .session
                    .borrow_mut()
                    .as_mut()
                    .filter(|s| s.generation == generation)
                    .is_some_and(|s| s.palette_cache.insert(&url, vivid));
                if changed {
                    app.refresh_story_visuals(slide);
                }
            });
        });
    }

    /// Lookahead prefetches `page + 1` after 80ms and `page + 2` after 150ms when allowed.
    fn schedule_story_lookahead(self: &Rc<Self>, generation: u64, page: usize) {
        self.story_runtime.prefetch_timer_1.stop();
        self.story_runtime.prefetch_timer_2.stop();
        for handle in self.story_runtime.prefetch_handles.borrow_mut().drain(..) {
            handle.abort();
        }
        if self.skips_prefetch() || network::offline() || self.art_hidden.get() {
            return;
        }
        let weak1 = Rc::downgrade(self);
        self.story_runtime.prefetch_timer_1.start(
            TimerMode::SingleShot,
            PREFETCH_NEXT_DELAY,
            move || {
                if let Some(app) = weak1.upgrade() {
                    app.prefetch_story_slide(generation, page + 1);
                }
            },
        );
        let weak2 = Rc::downgrade(self);
        self.story_runtime.prefetch_timer_2.start(
            TimerMode::SingleShot,
            PREFETCH_NEXT2_DELAY,
            move || {
                if let Some(app) = weak2.upgrade() {
                    app.prefetch_story_slide(generation, page + 2);
                }
            },
        );
    }

    fn prefetch_story_slide(&self, generation: u64, target_page: usize) {
        if self.skips_prefetch() || network::offline() || self.art_hidden.get() {
            return;
        }
        let urls = {
            let guard = self.story_runtime.session.borrow();
            let Some(session) = guard.as_ref().filter(|s| s.generation == generation) else {
                return;
            };
            let Some(&slide) = session.slides.get(target_page) else {
                return;
            };
            slide_artwork_urls(slide, &session.story)
        };
        let mut handles = self.story_runtime.prefetch_handles.borrow_mut();
        for url in urls {
            if let Some(h) = images::prefetch(&self.rt, &url, images::CARD) {
                handles.push(h);
            }
        }
    }

    /// Reloads active story artwork after the window comes back from hidden.
    pub(in crate::app) fn load_replay_story_art(self: &Rc<Self>) {
        if self.art_hidden.get() {
            return;
        }
        let info = {
            let guard = self.story_runtime.session.borrow();
            guard.as_ref().map(|s| {
                let slide = s.active_slide();
                (
                    s.generation,
                    slide,
                    StoryPalette::anchor_artwork_url(slide, &s.story).map(str::to_owned),
                )
            })
        };
        let Some((generation, slide, anchor)) = info else {
            return;
        };
        self.refresh_story_visuals(slide);
        self.load_active_story_slide_art(generation, slide, anchor);
    }

    fn load_story_art(
        self: &Rc<Self>,
        generation: u64,
        url: Option<String>,
        apply: impl FnOnce(&ReplayStory<'_>, Image) + 'static,
    ) {
        let open = move |app: &Rc<Self>| {
            !app.art_hidden.get()
                && app.ui().global::<ReplayStory>().get_open()
                && app
                    .story_runtime
                    .session
                    .borrow()
                    .as_ref()
                    .is_some_and(|s| s.generation == generation)
        };
        self.load_image_while(url, images::CARD, open, move |app, image| {
            if open(app) {
                apply(&app.ui().global::<ReplayStory>(), image);
            }
        });
    }

    fn sync_story_timer(self: &Rc<Self>) {
        let should_run = {
            let mut guard = self.story_runtime.session.borrow_mut();
            let Some(session) = guard.as_mut() else {
                self.story_runtime.story_timer.stop();
                return;
            };
            let run = session.can_run();
            if run {
                session.last_tick = Some(Instant::now());
            } else {
                session.last_tick = None;
            }
            run
        };
        if !should_run {
            self.story_runtime.story_timer.stop();
            return;
        }
        let weak = Rc::downgrade(self);
        self.story_runtime
            .story_timer
            .start(TimerMode::Repeated, STORY_TICK, move || {
                if let Some(app) = weak.upgrade() {
                    app.tick_replay_story();
                }
            });
    }

    fn tick_replay_story(self: &Rc<Self>) {
        let action = {
            let mut guard = self.story_runtime.session.borrow_mut();
            let Some(session) = guard.as_mut() else {
                self.story_runtime.story_timer.stop();
                return;
            };
            if !session.can_run() {
                session.last_tick = None;
                self.story_runtime.story_timer.stop();
                return;
            }
            let now = Instant::now();
            let dt = session
                .last_tick
                .replace(now)
                .map_or(0.0, |prev| now.duration_since(prev).as_secs_f32());
            session.elapsed_secs += dt;
            if session.elapsed_secs >= STORY_SLIDE_SECS {
                Some(session.page + 1)
            } else {
                let frac = (session.elapsed_secs / STORY_SLIDE_SECS).clamp(0.0, 1.0);
                self.ui().global::<ReplayStory>().set_progress(frac);
                None
            }
        };
        if let Some(next_page) = action {
            self.apply_story_page(next_page);
        }
    }

    pub(in crate::app) fn step_replay_story(self: &Rc<Self>, delta: i32) {
        let target = {
            let guard = self.story_runtime.session.borrow();
            let Some(session) = guard.as_ref() else {
                return;
            };
            if delta > 0 && session.active_slide() == ReplayStorySlide::Cover {
                drop(guard);
                self.start_replay_story();
                return;
            }
            let next = (session.page as i32 + delta).clamp(0, session.slides.len() as i32 - 1);
            (next as usize != session.page).then_some(next as usize)
        };
        if let Some(next) = target {
            self.apply_story_page(next);
        }
    }

    pub(in crate::app) fn jump_replay_story(self: &Rc<Self>, index: i32) {
        let Ok(idx) = usize::try_from(index) else {
            return;
        };
        self.apply_story_page(idx);
    }

    pub(in crate::app) fn start_replay_story(self: &Rc<Self>) {
        let next = {
            let mut guard = self.story_runtime.session.borrow_mut();
            let Some(session) = guard.as_mut() else {
                return;
            };
            if session.page + 1 >= session.slides.len() {
                return;
            }
            session.paused = false;
            session.page + 1
        };
        self.ui().global::<ReplayStory>().set_paused(false);
        self.apply_story_page(next);
    }

    pub(in crate::app) fn toggle_replay_story_pause(self: &Rc<Self>) {
        let slide = {
            let guard = self.story_runtime.session.borrow();
            let Some(session) = guard.as_ref() else {
                return;
            };
            session.active_slide()
        };
        if slide == ReplayStorySlide::Cover {
            self.start_replay_story();
            return;
        }
        if slide == ReplayStorySlide::Finale {
            return;
        }
        let paused = {
            let mut guard = self.story_runtime.session.borrow_mut();
            let Some(session) = guard.as_mut() else {
                return;
            };
            session.paused = !session.paused;
            session.paused
        };
        self.ui().global::<ReplayStory>().set_paused(paused);
        self.sync_story_timer();
    }

    pub(in crate::app) fn toggle_replay_story_mute(self: &Rc<Self>) {
        self.toggle_story_soundtrack_mute();
        self.sync_story_soundtrack_ui();
    }

    pub(in crate::app) fn set_replay_story_held(self: &Rc<Self>, held: bool) {
        {
            let mut guard = self.story_runtime.session.borrow_mut();
            let Some(session) = guard.as_mut() else {
                return;
            };
            session.held = held;
        }
        if held {
            let weak = Rc::downgrade(self);
            self.story_runtime.hold_dim_timer.start(
                TimerMode::SingleShot,
                HOLD_DIM_DELAY,
                move || {
                    if let Some(app) = weak.upgrade()
                        && app
                            .story_runtime
                            .session
                            .borrow()
                            .as_ref()
                            .is_some_and(|s| s.held)
                    {
                        app.ui().global::<ReplayStory>().set_chrome_dimmed(true);
                    }
                },
            );
        } else {
            self.story_runtime.hold_dim_timer.stop();
            self.ui().global::<ReplayStory>().set_chrome_dimmed(false);
        }
        self.sync_story_timer();
    }

    /// Pauses or resumes the Replay Story countdown when the main window hides or restores.
    pub(in crate::app) fn pause_story_hidden(&self, hidden: bool) {
        let mut guard = self.story_runtime.session.borrow_mut();
        let Some(session) = guard.as_mut() else {
            return;
        };
        session.hidden_paused = hidden;
        if hidden {
            session.last_tick = None;
            self.story_runtime.story_timer.stop();
            self.story_runtime.hold_dim_timer.stop();
            self.story_runtime.prefetch_timer_1.stop();
            self.story_runtime.prefetch_timer_2.stop();
        } else if session.can_run() {
            session.last_tick = Some(Instant::now());
            self.story_runtime.story_timer.restart();
        }
    }

    pub(in crate::app) fn close_replay_story(self: &Rc<Self>) {
        self.story_runtime.stop_timers();
        self.ui().global::<ReplayStory>().set_open(false);
        self.end_story_soundtrack(true);
        self.sync_story_soundtrack_ui();
    }

    pub(in crate::app) fn save_replay_card(self: &Rc<Self>) {
        let year = self.ui().global::<ReplayStory>().get_year();
        // Pause auto-advance while the save dialog is open so the chosen slide stays pinned.
        let paused = {
            let mut guard = self.story_runtime.session.borrow_mut();
            if let Some(session) = guard.as_mut()
                && !session.paused
                && session.active_slide() != ReplayStorySlide::Cover
                && session.active_slide() != ReplayStorySlide::Finale
            {
                session.paused = true;
                Some(session.generation)
            } else {
                None
            }
        };
        let resume = paused.map(|generation| {
            self.ui().global::<ReplayStory>().set_paused(true);
            self.sync_story_timer();
            ResumeStory(Rc::downgrade(self), generation)
        });
        let name = format!("{}.png", tr!("Replay {}", year));
        // `pick` drops this closure unrun on cancel, so `resume` lets the story go either way.
        self.pick(
            Pick::Save(name),
            |path| path,
            move |app, path| {
                let _resume = resume;
                app.render_replay_card(move |app, picture| app.save_picture(path, picture));
            },
        );
    }

    pub(in crate::app) fn copy_replay_card(self: &Rc<Self>) {
        self.render_replay_card(Self::copy_card);
    }

    /// Lets a story the save dialog paused run again, if it is still the same one and paused.
    fn resume_story(self: &Rc<Self>, generation: u64) {
        let resumed = match self.story_runtime.session.borrow_mut().as_mut() {
            Some(s) if s.generation == generation && s.paused => {
                s.paused = false;
                true
            }
            _ => false,
        };
        if resumed {
            self.ui().global::<ReplayStory>().set_paused(false);
            self.sync_story_timer();
        }
    }

    /// Renders the active slide at opaque 9:16 (1080x1920) for `then`: backdrop and chart on a
    /// worker, the card itself here.
    fn render_replay_card(
        self: &Rc<Self>,
        then: impl FnOnce(&Rc<Self>, Option<Picture>) + 'static,
    ) {
        if !self.ui().global::<ReplayStory>().get_open() {
            return;
        }
        let (generation, page, slide, palette, story, cover_art) = {
            let mut guard = self.story_runtime.session.borrow_mut();
            let Some(session) = guard.as_mut().filter(|s| !s.exporting) else {
                return;
            };
            session.exporting = true;
            let slide = session.active_slide();
            let palette =
                session
                    .palette_cache
                    .palette(slide, &session.story, session.fallback_accent);
            (
                session.generation,
                session.page,
                slide,
                palette,
                session.story.clone(),
                session.cover_art.clone(),
            )
        };
        self.ui().global::<ReplayStory>().set_exporting(true);
        self.sync_story_timer();
        let work = self.rt.spawn_blocking(move || {
            render_slide_visuals(slide, &story, &palette, &cover_art, true)
        });
        self.spawn(work, move |app, visuals| {
            let same_page = {
                let mut guard = app.story_runtime.session.borrow_mut();
                let Some(session) = guard.as_mut().filter(|s| s.generation == generation) else {
                    return;
                };
                session.exporting = false;
                session.page == page
            };
            let ui = app.ui();
            let src = ui.global::<ReplayStory>();
            src.set_exporting(false);
            app.sync_story_timer();
            let picture = match visuals {
                Ok((backdrop, chart)) if same_page && src.get_open() => {
                    app.draw_replay_card(slide, backdrop, chart)
                }
                // The story closed while it rendered.
                Ok(_) => None,
                Err(e) => {
                    log::warn!("Replay card render failed: {e}");
                    app.toast(tr!("Couldn't draw the picture"));
                    None
                }
            };
            then(app, picture);
        });
    }

    fn draw_replay_card(
        self: &Rc<Self>,
        slide: ReplayStorySlide,
        backdrop: Picture,
        chart: Option<Picture>,
    ) -> Option<Picture> {
        let ui = self.ui();
        let snapshot = {
            let card = match ReplayCardWindow::new() {
                Ok(card) => card,
                Err(e) => {
                    log::warn!("couldn't create Replay export window: {e}");
                    self.toast(tr!("Couldn't draw the picture"));
                    return None;
                }
            };
            card.global::<Theme>()
                .set_accent(ui.global::<Theme>().get_accent());
            card.set_export_kind(slide_id(slide).into());
            copy_story_global(
                &ui.global::<ReplayStory>(),
                &card.global::<ReplayStory>(),
                Image::from_rgba8(backdrop),
                chart_image(chart),
            );
            lyric_card::draw(&card, PhysicalSize::new(EXPORT_W, EXPORT_H))
        };
        // Offscreen ReplayCardWindow and temporary export textures are already dropped here.
        let mut picture = match snapshot {
            Ok(pic) => pic,
            Err(e) => {
                log::warn!("couldn't render Replay card: {e}");
                self.toast(tr!("Couldn't draw the picture"));
                return None;
            }
        };
        for px in picture.make_mut_slice() {
            px.a = 255;
        }
        Some(picture)
    }

    /// Releases story lists, artwork, and palette cache once the close animation finishes.
    pub(in crate::app) fn replay_story_closed(&self) {
        let ui = self.ui();
        let story = ui.global::<ReplayStory>();
        if story.get_open() {
            return;
        }
        self.story_runtime.stop_timers();
        *self.story_runtime.session.borrow_mut() = None;
        story.set_pages(ModelRc::default());
        story.set_chapter_titles(ModelRc::default());
        story.set_songs(ModelRc::default());
        story.set_song_plays(ModelRc::default());
        story.set_song_minutes(ModelRc::default());
        story.set_song_shares(ModelRc::default());
        story.set_song_initials(ModelRc::default());
        story.set_artists(ModelRc::default());
        story.set_artist_minutes(ModelRc::default());
        story.set_artist_initials(ModelRc::default());
        story.set_albums(ModelRc::default());
        story.set_album_plays(ModelRc::default());
        story.set_album_minutes(ModelRc::default());
        story.set_album_songs(ModelRc::default());
        story.set_album_initials(ModelRc::default());
        story.set_totals_metrics(ModelRc::default());
        story.set_month_active(ModelRc::default());
        story.set_eras(ModelRc::default());
        story.set_dayparts(ModelRc::default());
        story.set_streak_months(ModelRc::default());
        story.set_persona_traits(ModelRc::default());
        story.set_finale_art(ModelRc::default());
        story.set_finale_initials(ModelRc::default());
        story.set_finale_metrics(ModelRc::default());
        story.set_cover(Image::default());
        story.set_backdrop(Image::default());
        story.set_chart_image(Image::default());
        story.set_month_peak_art(Image::default());
        story.set_binge_song_art(Image::default());
    }

    /// Arms the save, unless one is waiting, which takes these plays too.
    pub(in crate::app) fn save_replay_soon(self: &Rc<Self>) {
        if self.replay_timer.running() {
            return;
        }
        self.after(&self.replay_timer, SAVE_AFTER, |app| app.save_replay());
    }

    /// Handed over here, so Replay opened while it writes still counts them.
    fn save_replay(self: &Rc<Self>) {
        self.flush_unsaved_replay();
        let save = self.rt.spawn_blocking(Replay::save);
        self.spawn(save, |app, saved| {
            if let Ok(Err(e)) = saved {
                log::warn!("could not save Replay: {e}");
                // Kept for the next try.
                app.save_replay_soon();
            }
        });
    }

    /// Forgets every play, those still to be saved too, then shows Replay
    /// afresh should it still be open.
    pub(in crate::app) fn clear_replay(self: &Rc<Self>) {
        self.forget_replay_state();
        let clear = self.rt.spawn_blocking(Replay::clear);
        self.spawn(clear, |app, cleared| {
            if let Ok(Err(e)) = &cleared {
                log::warn!("could not clear Replay: {e}");
            }
            if !matches!(cleared, Ok(Ok(()))) {
                app.toast(tr!("Couldn't clear Replay"));
            }
            let route = app.state.borrow().route.clone();
            if matches!(route, Route::Replay(_)) {
                app.navigate(route, false);
            }
        });
    }

    /// Saves what waits as the window goes away, so a crash or kill while
    /// away loses none.
    pub(in crate::app) fn save_replay_on_hide(self: &Rc<Self>) {
        if self.replay_timer.running() {
            self.replay_timer.stop();
            self.save_replay();
        }
    }

    /// On exit, on the UI thread, after any save still running; folds the WAL in for older builds.
    pub(in crate::app) fn save_replay_now(&self) {
        self.replay_timer.stop();
        self.flush_unsaved_replay();
        if let Err(e) = Replay::save_and_fold() {
            log::warn!("could not save Replay: {e}");
        }
    }
}

/// Renders a slide's backdrop and chart (premultiplied, if it has one), live or at export size.
fn render_slide_visuals(
    slide: ReplayStorySlide,
    story: &ReplayYearStory,
    palette: &StoryPalette,
    cover_art: &[Option<Picture>],
    export: bool,
) -> (Picture, Option<Picture>) {
    let backdrop = match (slide == ReplayStorySlide::Cover, export) {
        (true, false) => render_cover_backdrop(palette, cover_art, LIVE_COVER_W, LIVE_COVER_H),
        (true, true) => render_cover_backdrop(palette, cover_art, EXPORT_W, EXPORT_H),
        (false, false) => render_backdrop(palette, LIVE_BACKDROP_W, LIVE_BACKDROP_H, true),
        (false, true) => render_backdrop(palette, EXPORT_W, EXPORT_H, true),
    };
    let mul = if export { 3 } else { 2 };
    let chart = match slide {
        ReplayStorySlide::Totals => Some(render_vu_meter(
            story.total_minutes,
            palette,
            312 * mul,
            38 * mul,
        )),
        ReplayStorySlide::MonthlyArc => {
            let mins: [u64; 12] = std::array::from_fn(|i| story.months[i].minutes);
            let best = story.busiest_month_index.unwrap_or(0).min(11);
            Some(render_monthly_spectrum(
                &mins,
                best,
                &story.eras,
                palette,
                312 * mul,
                152 * mul,
            ))
        }
        ReplayStorySlide::Rhythm => story.rhythm.as_ref().map(|r| {
            render_rhythm_dial(
                &r.normalised_hours,
                r.peak_hour,
                r.dominant_daypart,
                palette,
                220 * mul,
            )
        }),
        ReplayStorySlide::Consistency => story.consistency.as_ref().map(|c| {
            let range = c.streak_week_range.as_ref().map(|r| (*r.start(), *r.end()));
            render_consistency_pulse(&c.weekly_intensity, range, palette, 312 * mul, 104 * mul)
        }),
        _ => None,
    };
    (backdrop, chart)
}

fn chart_image(chart: Option<Picture>) -> Image {
    chart.map_or_else(Image::default, Image::from_rgba8_premultiplied)
}

/// Copies the open story's properties onto an offscreen `ReplayCardWindow`'s `ReplayStory` global.
fn copy_story_global(
    src: &ReplayStory<'_>,
    dst: &ReplayStory<'_>,
    export_backdrop: Image,
    export_chart: Image,
) {
    dst.set_year(src.get_year());
    dst.set_is_light_chrome(src.get_is_light_chrome());
    dst.set_accent(src.get_accent());
    dst.set_secondary_accent(src.get_secondary_accent());
    dst.set_text_colour(src.get_text_colour());
    dst.set_text_secondary(src.get_text_secondary());
    dst.set_hairline(src.get_hairline());
    dst.set_card_surface(src.get_card_surface());
    dst.set_backdrop(export_backdrop);
    dst.set_cover(src.get_cover());
    dst.set_chart_image(export_chart);
    dst.set_totals_commentary(src.get_totals_commentary());
    dst.set_totals_minutes_text(src.get_totals_minutes_text());
    dst.set_totals_minutes_unit(src.get_totals_minutes_unit());
    dst.set_totals_metrics(src.get_totals_metrics());
    dst.set_totals_yoy(src.get_totals_yoy());
    dst.set_totals_yoy_negative(src.get_totals_yoy_negative());
    dst.set_first_play_date(src.get_first_play_date());
    dst.set_first_play_title(src.get_first_play_title());
    dst.set_first_play_artist(src.get_first_play_artist());
    dst.set_first_play_note(src.get_first_play_note());
    dst.set_first_play_initial(src.get_first_play_initial());
    dst.set_songs(src.get_songs());
    dst.set_song_plays(src.get_song_plays());
    dst.set_song_minutes(src.get_song_minutes());
    dst.set_song_shares(src.get_song_shares());
    dst.set_song_initials(src.get_song_initials());
    dst.set_artists(src.get_artists());
    dst.set_artist_minutes(src.get_artist_minutes());
    dst.set_artist_initials(src.get_artist_initials());
    dst.set_albums(src.get_albums());
    dst.set_album_plays(src.get_album_plays());
    dst.set_album_minutes(src.get_album_minutes());
    dst.set_album_songs(src.get_album_songs());
    dst.set_album_initials(src.get_album_initials());
    dst.set_best_name(src.get_best_name());
    dst.set_best_minutes(src.get_best_minutes());
    dst.set_best_month(src.get_best_month());
    dst.set_month_peak_song(src.get_month_peak_song());
    dst.set_month_peak_art(src.get_month_peak_art());
    dst.set_month_peak_initial(src.get_month_peak_initial());
    dst.set_month_active(src.get_month_active());
    dst.set_eras(src.get_eras());
    dst.set_binge_date(src.get_binge_date());
    dst.set_binge_minutes_text(src.get_binge_minutes_text());
    dst.set_binge_minutes_unit(src.get_binge_minutes_unit());
    dst.set_binge_hours(src.get_binge_hours());
    dst.set_binge_plays(src.get_binge_plays());
    dst.set_binge_scope(src.get_binge_scope());
    dst.set_binge_song_title(src.get_binge_song_title());
    dst.set_binge_song_artist(src.get_binge_song_artist());
    dst.set_binge_song_art(src.get_binge_song_art());
    dst.set_binge_song_initial(src.get_binge_song_initial());
    dst.set_rhythm_headline(src.get_rhythm_headline());
    dst.set_rhythm_peak_hour(src.get_rhythm_peak_hour());
    dst.set_rhythm_peak_index(src.get_rhythm_peak_index());
    dst.set_dayparts(src.get_dayparts());
    dst.set_active_days_text(src.get_active_days_text());
    dst.set_active_days_unit(src.get_active_days_unit());
    dst.set_elapsed_days_text(src.get_elapsed_days_text());
    dst.set_has_streak(src.get_has_streak());
    dst.set_streak_text(src.get_streak_text());
    dst.set_streak_unit(src.get_streak_unit());
    dst.set_best_weekday(src.get_best_weekday());
    dst.set_consistency_footer(src.get_consistency_footer());
    dst.set_streak_months(src.get_streak_months());
    dst.set_persona_icon(src.get_persona_icon());
    dst.set_persona_title(src.get_persona_title());
    dst.set_persona_evidence(src.get_persona_evidence());
    dst.set_persona_traits(src.get_persona_traits());
    dst.set_finale_art(src.get_finale_art());
    dst.set_finale_initials(src.get_finale_initials());
    dst.set_finale_persona_icon(src.get_finale_persona_icon());
    dst.set_finale_persona_title(src.get_finale_persona_title());
    dst.set_finale_catalogue(src.get_finale_catalogue());
    dst.set_finale_top_song(src.get_finale_top_song());
    dst.set_finale_top_song_artist(src.get_finale_top_song_artist());
    dst.set_finale_top_artist(src.get_finale_top_artist());
    dst.set_finale_top_artist_meta(src.get_finale_top_artist_meta());
    dst.set_finale_metrics(src.get_finale_metrics());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(year: i32, month: u8, day: u8) -> time::Date {
        time::Date::from_calendar_date(year, time::Month::try_from(month).unwrap(), day).unwrap()
    }

    #[test]
    fn names_periods_from_today_including_day_presets_and_ranges() {
        // 11 November 2026 is a Wednesday
        let today = date(2026, 11, 11);
        let month = |year, month| ReplayPeriod::Month(ReplayMonth { year, month });
        assert_eq!(title(month(2026, 11), today), "This month");
        assert_eq!(title(ReplayPeriod::Year(2026), today), "This year");
        assert_eq!(title(month(2026, 10), today), "October");
        assert_eq!(title(month(2025, 10), today), "October 2025");
        assert_eq!(title(ReplayPeriod::Year(2025), today), "2025");
        assert_eq!(title(ReplayPeriod::AllTime, today), "All time");

        assert_eq!(
            title(ReplayPeriod::Days(ReplayDays::single(today)), today),
            "Today"
        );
        assert_eq!(
            title(
                ReplayPeriod::Days(ReplayDays::single(date(2026, 11, 10))),
                today
            ),
            "Yesterday"
        );
        assert_eq!(
            title(
                ReplayPeriod::Days(ReplayDays::new(date(2026, 11, 9), today)),
                today
            ),
            "This week"
        );
        assert_eq!(
            title(
                ReplayPeriod::Days(ReplayDays::new(date(2026, 11, 2), date(2026, 11, 8))),
                today
            ),
            "Last week"
        );
        assert_eq!(
            title(
                ReplayPeriod::Days(ReplayDays::single(date(2026, 10, 5))),
                today
            ),
            "5 October 2026"
        );
        assert_eq!(
            title(
                ReplayPeriod::Days(ReplayDays::new(date(2026, 10, 5), date(2026, 10, 12))),
                today
            ),
            "5 October – 12 October"
        );
        assert_eq!(
            title(
                ReplayPeriod::Days(ReplayDays::new(date(2025, 10, 5), date(2025, 10, 12))),
                today
            ),
            "5 October 2025 – 12 October 2025"
        );
        assert_eq!(
            title(
                ReplayPeriod::Days(ReplayDays::new(date(2025, 12, 28), date(2026, 1, 3))),
                today
            ),
            "28 December 2025 – 3 January 2026"
        );
    }

    #[test]
    fn replay_choices_deduplicates_monday_and_handles_custom_ranges() {
        let replay = Replay::default();
        // 9 November 2026 is a Monday, so This week collapses into Today
        let monday = date(2026, 11, 9);
        assert_eq!(week_start(monday), monday);
        let mon_choices = replay_choices(
            ReplayPeriod::Month(ReplayMonth::from(monday)),
            &replay,
            monday,
        );
        let mon_labels: Vec<String> = mon_choices.iter().map(|&p| title(p, monday)).collect();
        assert_eq!(
            mon_labels,
            [
                "Today",
                "Yesterday",
                "Last week",
                "This month",
                "This year",
                "All time",
            ]
        );

        // 11 November 2026 is a Wednesday, so all four recent presets appear
        let wed = date(2026, 11, 11);
        assert_eq!(week_start(wed), monday);
        let yesterday = ReplayPeriod::Days(ReplayDays::single(date(2026, 11, 10)));
        let matching_preset = replay_choices(yesterday, &replay, wed);
        let wed_labels: Vec<String> = matching_preset.iter().map(|&p| title(p, wed)).collect();
        assert_eq!(
            wed_labels,
            [
                "Today",
                "Yesterday",
                "This week",
                "Last week",
                "This month",
                "This year",
                "All time",
            ]
        );

        // a custom range not matching any preset appends at the end
        let custom = ReplayPeriod::Days(ReplayDays::new(date(2026, 10, 1), date(2026, 10, 10)));
        let with_custom = replay_choices(custom, &replay, wed);
        assert_eq!(with_custom.last(), Some(&custom));
        assert_eq!(with_custom.len(), matching_preset.len() + 1);
    }

    #[test]
    fn partial_summary_page_shows_minutes_only() {
        let today = date(2026, 11, 11);
        let period = ReplayPeriod::Days(ReplayDays::new(date(2025, 1, 1), date(2025, 1, 5)));
        let built = page(
            period,
            today,
            Summary {
                minutes: 10,
                partial: true,
                ..Default::default()
            },
        );
        let header = built.header.unwrap();
        assert_eq!(header.title, "1 January 2025 – 5 January 2025");
        assert_eq!(header.subtitle, "10 minutes listened");
        assert!(header.meta.is_empty());
        assert!(built.sections.is_empty());

        let one_min = page(
            period,
            today,
            Summary {
                minutes: 1,
                partial: true,
                ..Default::default()
            },
        );
        assert_eq!(one_min.header.unwrap().subtitle, "1 minute listened");

        let quiet = page(period, today, Summary::default());
        let quiet_header = quiet.header.unwrap();
        assert_eq!(quiet_header.subtitle, "Nothing played yet");
        assert!(quiet_header.meta.is_empty());
    }

    #[test]
    fn range_picker_state_clamps_steps_and_anchors_picks() {
        let today = date(2026, 12, 11);
        let min = oldest_kept_date(today);
        assert_eq!(min, date(2024, 1, 1));

        let mut picker = RangePickerState::new_for(ReplayPeriod::AllTime, today);
        assert_eq!((picker.from, picker.through), (today, today));
        assert_eq!(
            picker.viewing,
            ReplayMonth {
                year: 2026,
                month: 12
            }
        );
        assert!(!picker.picking_to);
        assert!(picker.can_prev());
        assert!(!picker.can_next());

        // stepping past max clamps at max, stepping across years moves cleanly
        picker.step_month(1);
        assert_eq!(
            picker.viewing,
            ReplayMonth {
                year: 2026,
                month: 12
            }
        );
        picker.step_month(-12);
        assert_eq!(
            picker.viewing,
            ReplayMonth {
                year: 2025,
                month: 12
            }
        );
        picker.step_month(1);
        assert_eq!(
            picker.viewing,
            ReplayMonth {
                year: 2026,
                month: 1
            }
        );
        picker.step_month(-1);
        assert_eq!(
            picker.viewing,
            ReplayMonth {
                year: 2025,
                month: 12
            }
        );
        picker.step_month(i32::MIN);
        assert_eq!(
            picker.viewing,
            ReplayMonth {
                year: 2024,
                month: 1
            }
        );
        assert!(!picker.can_prev());
        assert!(picker.can_next());
        picker.step_month(i32::MAX);
        assert_eq!(
            picker.viewing,
            ReplayMonth {
                year: 2026,
                month: 12
            }
        );
        assert!(!picker.can_next());

        // out-of-range days (past today or invalid day numbers) are ignored
        picker.pick_day(12);
        picker.pick_day(0);
        picker.pick_day(32);
        assert_eq!(
            (picker.from, picker.through, picker.picking_to),
            (today, today, false)
        );

        // choosing From <= through keeps through and advances to picking To
        picker.pick_day(5);
        assert_eq!(
            (picker.from, picker.through, picker.picking_to),
            (date(2026, 12, 5), today, true)
        );
        // choosing To >= from finishes the span and returns to picking From
        picker.pick_day(8);
        assert_eq!(
            (picker.from, picker.through, picker.picking_to),
            (date(2026, 12, 5), date(2026, 12, 8), false)
        );

        // choosing From > through collapses to the new future start date instead of swapping stale through in
        picker.pick_day(10);
        assert_eq!(
            (picker.from, picker.through, picker.picking_to),
            (date(2026, 12, 10), date(2026, 12, 10), true)
        );
        // choosing To < from anchors a fresh range at the earlier day and stays on picking To
        picker.pick_day(3);
        assert_eq!(
            (picker.from, picker.through, picker.picking_to),
            (date(2026, 12, 3), date(2026, 12, 3), true)
        );
        picker.pick_day(7);
        assert_eq!(
            (picker.from, picker.through, picker.picking_to),
            (date(2026, 12, 3), date(2026, 12, 7), false)
        );
        assert_eq!(
            picker.days_range(),
            ReplayDays::new(date(2026, 12, 3), date(2026, 12, 7))
        );

        // picking the same day while choosing To yields a single-day span and resets to From
        picker.pick_day(6);
        assert_eq!(
            (picker.from, picker.through, picker.picking_to),
            (date(2026, 12, 6), date(2026, 12, 7), true)
        );
        picker.pick_day(6);
        assert_eq!(
            (picker.from, picker.through, picker.picking_to),
            (date(2026, 12, 6), date(2026, 12, 6), false)
        );

        // existing Days period outside [min, max] clamps into bounds and handles cross-month future From
        let out_of_bounds = ReplayPeriod::Days(ReplayDays::new(date(2020, 5, 5), date(2027, 1, 1)));
        let clamped = RangePickerState::new_for(out_of_bounds, today);
        assert_eq!((clamped.from, clamped.through), (min, today));
        assert_eq!(
            clamped.viewing,
            ReplayMonth {
                year: 2024,
                month: 1
            }
        );

        let mut cross = RangePickerState::new_for(
            ReplayPeriod::Days(ReplayDays::new(date(2026, 10, 5), date(2026, 10, 12))),
            today,
        );
        cross.step_month(1);
        cross.pick_day(4);
        assert_eq!(
            (cross.from, cross.through, cross.picking_to),
            (date(2026, 11, 4), date(2026, 11, 4), true)
        );
        cross.step_month(-1);
        cross.pick_day(20);
        assert_eq!(
            (cross.from, cross.through, cross.picking_to),
            (date(2026, 10, 20), date(2026, 10, 20), true)
        );
        cross.step_month(1);
        cross.pick_day(2);
        assert_eq!(
            (cross.from, cross.through, cross.picking_to),
            (date(2026, 10, 20), date(2026, 11, 2), false)
        );
    }

    #[test]
    fn range_calendar_grid_marks_blanks_bounds_edges_and_span() {
        // 1 November 2026 is a Sunday -> 6 leading blanks, 30 days, 6 trailing blanks = 42 cells
        let state = RangePickerState {
            from: date(2026, 11, 5),
            through: date(2026, 11, 9),
            viewing: ReplayMonth {
                year: 2026,
                month: 11,
            },
            min: date(2026, 11, 3),
            max: date(2026, 11, 20),
            picking_to: false,
        };
        let (cells, rows) = range_calendar_grid(&state);
        assert_eq!(rows, 6);
        assert_eq!(cells.len(), 42);
        assert!(
            cells[..6]
                .iter()
                .all(|c| c.blank && c.day == 0 && !c.disabled)
        );
        assert!(
            cells[36..]
                .iter()
                .all(|c| c.blank && c.day == 0 && !c.disabled)
        );

        // days 1..=2 before min and 21..=30 after max are disabled
        let cell = |d: usize| &cells[6 + d - 1];
        for d in [1, 2, 21, 30] {
            let c = cell(d);
            assert!(!c.blank && c.disabled && !c.edge && !c.in_range, "day {d}");
            assert_eq!(c.day, d as i32);
            assert_eq!(c.label.as_str(), d.to_string().as_str());
        }
        // in-bounds days outside [from, through] are enabled and unmarked
        for d in [3, 4, 10, 20] {
            let c = cell(d);
            assert!(!c.disabled && !c.edge && !c.in_range, "day {d}");
        }
        // endpoints are edge only, strict interior days are in_range only
        for d in [5, 9] {
            let c = cell(d);
            assert!(!c.disabled && c.edge && !c.in_range, "day {d}");
        }
        for d in [6, 7, 8] {
            let c = cell(d);
            assert!(!c.disabled && !c.edge && c.in_range, "day {d}");
        }

        // single-day selection marks only that one day as edge with no in_range cells
        let single = RangePickerState {
            from: date(2026, 11, 11),
            through: date(2026, 11, 11),
            ..state.clone()
        };
        let (single_cells, _) = range_calendar_grid(&single);
        assert_eq!(single_cells.iter().filter(|c| c.edge).count(), 1);
        assert!(single_cells.iter().all(|c| !c.in_range));
        assert!(single_cells[6 + 10].edge);

        // cross-month span marks all visible days inside the span as in_range
        let spanning = RangePickerState {
            from: date(2026, 10, 20),
            through: date(2026, 12, 5),
            min: date(2026, 1, 1),
            max: date(2026, 12, 31),
            ..state
        };
        let (span_cells, _) = range_calendar_grid(&spanning);
        let active: Vec<&RangeDay> = span_cells.iter().filter(|c| !c.blank).collect();
        assert_eq!(active.len(), 30);
        assert!(active.iter().all(|c| c.in_range && !c.edge && !c.disabled));

        // invalid month numbers yield an empty range grid instead of panicking
        let invalid = RangePickerState {
            viewing: ReplayMonth {
                year: 2026,
                month: 13,
            },
            ..spanning
        };
        let (invalid_cells, invalid_rows) = range_calendar_grid(&invalid);
        assert!(invalid_cells.is_empty());
        assert_eq!(invalid_rows, 0);
    }

    #[test]
    fn builds_artist_replay_rows_and_strips_synthetic_section() {
        let downloads = Downloads::default();
        let episodes = Episodes::default();
        let selected = HashSet::new();

        let with_songs = ReplayArtist {
            minutes: 1,
            plays: 4,
            rank: 2,
            songs: vec![
                api::Track {
                    id: "vid11111111".into(),
                    title: "Track One".into(),
                    ..Default::default()
                },
                api::Track {
                    id: "vid22222222".into(),
                    title: "Track Two".into(),
                    ..Default::default()
                },
            ],
        };
        let rows = build_artist_replay_rows(
            &with_songs,
            Some(3),
            &downloads,
            &episodes,
            &selected,
            |id| id == "vid22222222",
        );
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0].kind, RowKind::Title);
        assert_eq!(rows[0].title, "You and this artist");
        assert_eq!(rows[0].sort_index, -1);
        assert_eq!(rows[0].section, -1);
        assert_eq!(rows[1].kind, RowKind::ArtistReplay);
        assert_eq!(rows[1].label, "1 minute listened");
        assert_eq!(rows[1].title, "4 plays  \u{2022}  #2 of your artists");
        assert_eq!(rows[2].kind, RowKind::Title);
        assert_eq!(rows[2].title, "Your most played");
        assert_eq!(rows[2].section, 3);
        assert_eq!(rows[3].kind, RowKind::Track);
        assert_eq!(rows[3].section, 3);
        assert_eq!(rows[3].index, 0);
        assert_eq!(rows[3].track.title, "Track One");
        assert!(!rows[3].track.download_failed);
        assert!(rows[3].track.download_error.is_empty());
        assert_eq!(rows[4].kind, RowKind::Track);
        assert_eq!(rows[4].section, 3);
        assert_eq!(rows[4].index, 1);
        assert!(rows[4].track.download_failed);
        assert!(rows[4].track.download_error.is_empty());

        let stats_only = ReplayArtist {
            minutes: 12,
            plays: 1,
            rank: 1,
            songs: Vec::new(),
        };
        let short =
            build_artist_replay_rows(&stats_only, None, &downloads, &episodes, &selected, |_| {
                false
            });
        assert_eq!(short.len(), 2);
        assert_eq!(short[1].label, "12 minutes listened");
        assert_eq!(short[1].title, "1 play  \u{2022}  #1 of your artists");

        // strip_artist_replay_section strips all synthetic sections without cloning clean caches
        let cached = Rc::new(Page {
            sections: vec![Section::Tracks {
                title: "Songs".into(),
                tracks: Vec::new(),
                mode: QueueMode::Section,
                numbered: false,
            }],
            ..Default::default()
        });
        let mut live = Rc::clone(&cached);
        strip_artist_replay_section(&mut live);
        assert!(Rc::ptr_eq(&cached, &live));

        let appended = append_artist_replay_to_page(
            &mut live,
            &with_songs,
            &downloads,
            &episodes,
            &selected,
            |id| id == "vid22222222",
        );
        assert_eq!(appended.len(), 5);
        assert!(!appended[3].track.download_failed);
        assert!(appended[4].track.download_failed);
        assert!(appended[4].track.download_error.is_empty());
        assert_eq!(cached.sections.len(), 1);
        assert_eq!(live.sections.len(), 2);

        // re-appending onto an uncached page never duplicates Your most played or clones Rc
        let live_ptr = Rc::as_ptr(&live);
        let again = append_artist_replay_to_page(
            &mut live,
            &with_songs,
            &downloads,
            &episodes,
            &selected,
            |_| false,
        );
        assert_eq!(again.len(), 5);
        assert_eq!(live.sections.len(), 2);
        assert_eq!(Rc::as_ptr(&live), live_ptr);

        // pushing duplicate synthetic sections still cleans back down to the original list
        Rc::make_mut(&mut live).sections.push(Section::Tracks {
            title: tr!("Your most played").to_owned(),
            tracks: with_songs.songs.clone(),
            mode: QueueMode::Section,
            numbered: false,
        });
        assert_eq!(live.sections.len(), 3);
        strip_artist_replay_section(&mut live);
        assert_eq!(live.sections.len(), 1);
        strip_artist_replay_section(&mut live);
        assert_eq!(live.sections.len(), 1);

        // active artist Replay cache distinguishes hits, empty hits, mismatches, and clears
        let route = Route::Artist("UCa".into());
        clear_artist_replay_cache();
        assert_eq!(cached_artist_replay(&route, "UCa", "Alpha"), None);
        store_artist_replay_cache(
            route.clone(),
            "UCa".into(),
            "Alpha".into(),
            Some(with_songs.clone()),
        );
        assert_eq!(
            cached_artist_replay(&route, "UCa", "Alpha"),
            Some(Some(with_songs))
        );
        assert_eq!(cached_artist_replay(&route, "UCb", "Alpha"), None);
        assert_eq!(
            cached_artist_replay(&Route::Artist("UCb".into()), "UCa", "Alpha"),
            None
        );
        store_artist_replay_cache(route.clone(), "UCa".into(), "Alpha".into(), None);
        assert_eq!(cached_artist_replay(&route, "UCa", "Alpha"), Some(None));
        clear_artist_replay_cache();
        assert_eq!(cached_artist_replay(&route, "UCa", "Alpha"), None);
    }

    #[test]
    fn story_cache_lru_tracks_four_years_and_ignores_live_rev_for_past_years() {
        let today = date(2026, 12, 17);
        let past_a = StoryCacheKey::new(2025, 3, 10, today, "en");
        let past_b = StoryCacheKey::new(2025, 3, 99, today, "en");
        assert_eq!(past_a, past_b, "past years survive live plays");

        let cur_a = StoryCacheKey::new(2026, 3, 10, today, "en");
        let cur_b = StoryCacheKey::new(2026, 3, 11, today, "en");
        assert_ne!(cur_a, cur_b, "current year invalidates on live plays");

        let mut cache = ReplayViewCache::default();
        let make_story = |year: i32| {
            let mut replay = Replay::default();
            let ts = time::OffsetDateTime::new_utc(date(year, 6, 15), time::Time::MIDNIGHT);
            replay.record(
                &api::Track {
                    id: format!("vid{year}"),
                    title: format!("Song {year}"),
                    artists: vec![api::ArtistRef {
                        name: "Artist".into(),
                        id: Some("UC1".into()),
                    }],
                    ..Default::default()
                },
                Duration::from_millis(180_000),
                ts,
            );
            replay.year_story(year, ts, None).unwrap()
        };
        for y in 2022..=2026 {
            let k = StoryCacheKey::new(y, 0, 1, today, "en");
            cache.store_story(k, make_story(y));
        }
        assert!(
            cache.cached_for_year(2022).is_none(),
            "evicted past 4-entry LRU"
        );
        assert!(cache.cached_for_year(2023).is_some());
        assert!(cache.cached_for_year(2026).is_some());

        let portrait = "https://lh3.googleusercontent.com/avatar=w240-h240-l80-rj";
        let map = HashMap::from([("UC1".to_owned(), portrait.to_owned())]);
        cache.patch_artist_thumbnails(&map);
        let (_, patched) = cache.cached_for_year(2026).unwrap();
        assert_eq!(patched.top_artists[0].thumbnail.as_deref(), Some(portrait));
    }

    #[test]
    fn cached_artist_thumbnails_prefers_square_avatars_over_artist_headers() {
        use crate::app::state::PageStamp;

        let stamp = PageStamp {
            fetched_at: 1,
            touched: 1,
            version: 1,
            first_version: 1,
        };
        let avatar = "https://lh3.googleusercontent.com/square=w240-h240-l80-rj";
        let header_url = "https://lh3.googleusercontent.com/banner=w1200-h500-l80-rj";
        let only_header = "https://lh3.googleusercontent.com/onlyheader=w600-h600-l80-rj";

        let mut cache: HashMap<Route, (Rc<Page>, PageStamp)> = HashMap::new();
        cache.insert(
            Route::LibraryArtists,
            (
                Rc::new(Page {
                    sections: vec![Section::Cards {
                        title: "Artists".into(),
                        cards: vec![api::Card {
                            thumb: Some(avatar.into()),
                            ..api::Card::bare(CardKind::Artist, "UC1", "One")
                        }],
                        layout: CardLayout::Grid,
                    }],
                    ..Default::default()
                }),
                stamp,
            ),
        );
        cache.insert(
            Route::Artist("UC1".into()),
            (
                Rc::new(Page {
                    header: Some(Header {
                        thumb: Some(header_url.into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                stamp,
            ),
        );
        cache.insert(
            Route::Artist("UC2".into()),
            (
                Rc::new(Page {
                    header: Some(Header {
                        thumb: Some(only_header.into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                stamp,
            ),
        );
        cache.insert(
            Route::Artist("UCbad".into()),
            (
                Rc::new(Page {
                    header: Some(Header {
                        thumb: Some("https://evil.example/bad.jpg".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                stamp,
            ),
        );

        let found =
            cached_artist_thumbnails_in(&cache, &["UC1".into(), "UC2".into(), "UCbad".into()]);
        assert_eq!(found.get("UC1").map(String::as_str), Some(avatar));
        assert_eq!(
            found.get("UC2").map(String::as_str),
            Some("https://lh3.googleusercontent.com/onlyheader=w240-h240-l80-rj")
        );
        assert!(
            !found.contains_key("UCbad"),
            "untrusted portrait host rejected"
        );
    }

    #[test]
    fn formats_story_helpers_and_streak_month_overlap() {
        assert_eq!(format_grouped(950), "950");
        assert_eq!(format_grouped(12_345), "12,345");
        assert_eq!(fallback_initial("  “Alpha”"), "A");
        assert_eq!(fallback_initial("!!!"), "");
        assert_eq!(era_span(3, 3), "MAR");
        assert_eq!(era_span(3, 5), "MAR–MAY");
        assert!(month_overlaps_streak(0, 52, Some((0, 3))));
        assert!(!month_overlaps_streak(6, 52, Some((0, 3))));
        assert!(!month_overlaps_streak(0, 52, None));
        assert_eq!(totals_commentary(35_000), "Barely a quiet moment all year.");
        assert_eq!(
            totals_commentary(12_000),
            "Headphones practically lived on."
        );
        assert_eq!(totals_commentary(3_000), "Always something spinning.");
        assert_eq!(totals_commentary(500), "Short set, good taste.");
    }

    #[test]
    fn busiest_is_the_earliest_of_a_tie() {
        let mut months = [0; 12];
        assert_eq!(busiest(&months), (0, 0));
        months[2] = 40;
        months[7] = 40;
        months[9] = 12;
        assert_eq!(busiest(&months), (2, 40));
        assert_eq!(month_name(3), "March");
    }

    #[test]
    fn builds_calendar_grid_clock_bars_and_milestone_tiles() {
        let nov = ReplayMonth {
            year: 2026,
            month: 11,
        };
        // 1 Nov 2026 is a Sunday -> 6 leading blanks, 30 days -> 36 cells -> 6 rows = 42 cells.
        let (cells, rows, peak_day, peak) = calendar_grid(nov, &[10, 0, 40]).unwrap();
        assert_eq!(rows, 6);
        assert_eq!(cells.len(), 42);
        assert!(cells[..6].iter().all(|c| c.blank));
        assert_eq!(cells[6].label, "1");
        assert!(cells[6].active);
        assert!((cells[6].share - 0.25).abs() < 1e-6);
        assert!(!cells[7].active);
        assert_eq!(cells[8].label, "3");
        assert!((cells[8].share - 1.0).abs() < 1e-6);
        assert_eq!(peak, 40);
        assert!(peak_day.contains("3 November"), "{peak_day}");
        assert!(
            calendar_grid(
                ReplayMonth {
                    year: 2026,
                    month: 0
                },
                &[10]
            )
            .is_none()
        );

        let mut hours = [0; 24];
        hours[21] = 60;
        hours[8] = 30;
        let (bars, label, peak) = clock_bars(&hours).unwrap();
        assert_eq!(bars.len(), 24);
        assert!(bars[21].best && !bars[8].best);
        assert!((bars[8].share - 0.5).abs() < 1e-6);
        assert_eq!(peak, 60);
        assert_eq!(label, "Most around 21:00");

        let milestones = Milestones {
            hours: Some(50),
            streak: 4,
            longest_streak: 10,
            songs: vec![crate::settings::MilestoneSong {
                track: api::Track {
                    title: "Let It Happen".into(),
                    ..Default::default()
                },
                plays: 100,
            }],
            artist_run: Some(("Tame Impala".into(), 3)),
            top_artists: vec![crate::settings::MilestoneYear {
                year: 2026,
                artist: api::Card::bare(api::CardKind::Artist, "UC1", "Tame Impala"),
            }],
        };
        let tiles = milestone_tiles(&milestones);
        assert_eq!(tiles.len(), 6);
        assert_eq!(tiles[0].value, "50 hours");
        assert_eq!(tiles[1].value, "4 days");
        assert_eq!(tiles[2].value, "10 days");
        assert_eq!(tiles[3].label, "Let It Happen");
        assert_eq!(tiles[4].value, "Tame Impala");
        assert_eq!(tiles[4].label, "Top artist 3 months running");
        assert_eq!(tiles[5].label, "Top artist of 2026");
    }

    #[test]
    fn builds_week_bars_and_change_tiles() {
        let (bars, peak_day, peak) = week_bars(&[0, 30, 0, 0, 60, 60, 0]).unwrap();
        assert_eq!(bars.len(), 7);
        assert!(bars[4].best && !bars[5].best, "the first of a tie");
        assert!((bars[1].share - 0.5).abs() < 1e-6);
        assert_eq!((peak_day.as_str(), peak), ("Friday", 60));
        assert!(week_bars(&[0; 7]).is_none());

        let tile = change_tile((0.5, 30));
        assert_eq!(tile.value, "+50%");
        assert_eq!(tile.label, "Against the 30 days before");
        assert_eq!(change_tile((-0.083, 14)).value, "-8%");
        assert_eq!(change_tile((-0.004, 7)).value, "+0%");
    }
}
