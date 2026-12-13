//! Replay's page: what played most on this PC in a month, a year or ever,
//! read off the UI thread only as it opens. Its plays are saved a while
//! after the first since the last save, as the file runs to megabytes.

mod history_import;

use std::{cell::RefCell, collections::HashSet, rc::Rc, time::Duration};

use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, VecModel};

pub(in crate::app) use history_import::HistoryImportState;

use crate::app::{App, browse::items::track_row_with, local_now, now_playing::lyric_card::Picture};
use crate::{
    Api as ApiGlobal, MilestoneTile, RangeDay, ReplayBar, ReplayCardWindow, ReplayDay,
    ReplayExtras, ReplayRange, ReplayStory, RowItem, RowKind, StoryRow,
    api::{
        self, CardLayout, Header, Page, QueueMode, ReplayDays, ReplayMonth, ReplayPeriod, Route,
        Section,
    },
    downloads::Downloads,
    i18n::{self, tr, trn},
    images,
    settings::{Episodes, Milestones, Replay, ReplayArtist, Summary, oldest_kept_date},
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

struct ReplayData {
    periods: Vec<ReplayPeriod>,
    summary: Option<Summary>,
    year: Option<(i32, [u64; 12])>,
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
    let (best_idx, peak) = minutes
        .iter()
        .copied()
        .enumerate()
        .fold(
            (0, 0),
            |best, (i, mins)| if mins > best.1 { (i, mins) } else { best },
        );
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
    let (best_idx, peak) = best_month(months);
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
    let (best_idx, peak) = minutes
        .iter()
        .copied()
        .enumerate()
        .fold(
            (0, 0),
            |best, (i, mins)| if mins > best.1 { (i, mins) } else { best },
        );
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

/// Monday first, as Lily's calendar is.
fn weekday_name(index: usize) -> &'static str {
    match index {
        0 => tr!("Monday"),
        1 => tr!("Tuesday"),
        2 => tr!("Wednesday"),
        3 => tr!("Thursday"),
        4 => tr!("Friday"),
        5 => tr!("Saturday"),
        _ => tr!("Sunday"),
    }
}

/// Unlabelled, as the page gives them the calendar's day letters.
fn week_bars(week: &[u64; 7]) -> Option<(Vec<ReplayBar>, String, u64)> {
    let (bars, best, peak) = peak_bars(week)?;
    Some((bars, weekday_name(best).into(), peak))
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

/// A signed whole percent, so no change reads "+0%".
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

fn month_of_date(date: time::Date) -> ReplayMonth {
    ReplayMonth {
        year: date.year(),
        month: u8::from(date.month()),
    }
}

pub(in crate::app) fn this_month() -> ReplayMonth {
    month_of_date(local_now().date())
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
            viewing: month_of_date(from),
            min,
            max,
            picking_to: false,
        }
    }

    pub(in crate::app) fn can_prev(&self) -> bool {
        self.viewing > month_of_date(self.min)
    }

    pub(in crate::app) fn can_next(&self) -> bool {
        self.viewing < month_of_date(self.max)
    }

    pub(in crate::app) fn step_month(&mut self, delta: i32) {
        let to_months = |m: ReplayMonth| m.year * 12 + i32::from(m.month - 1);
        let min_m = to_months(month_of_date(self.min));
        let max_m = to_months(month_of_date(self.max));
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
    choices.extend(replay.periods(month_of_date(today)));
    if !choices.contains(&shown) {
        choices.push(shown);
    }
    choices
}

/// As the period pills name it.
fn title(period: ReplayPeriod, today: time::Date) -> String {
    let now = month_of_date(today);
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

/// A year as Replay last showed it, told a page at a time.
pub(in crate::app) struct Story {
    year: i32,
    summary: Summary,
    /// Minutes heard each month, January first.
    months: [u64; 12],
}

/// The story's pages, each only with something to show.
fn story_pages(summary: &Summary, months: &[u64; 12]) -> Vec<&'static str> {
    [
        ("minutes", summary.minutes > 0),
        ("top-song", !summary.songs.is_empty()),
        ("songs", summary.songs.len() > 1),
        ("artist", !summary.artists.is_empty()),
        ("artists", summary.artists.len() > 1),
        ("albums", !summary.albums.is_empty()),
        ("month", months.iter().any(|&m| m > 0)),
        ("summary", true),
    ]
    .into_iter()
    .filter_map(|(page, shown)| shown.then_some(page))
    .collect()
}

/// The month heard most, the earliest of a tie, and its minutes.
fn best_month(months: &[u64; 12]) -> (usize, u64) {
    (months.iter().copied().enumerate()).fold(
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
        clear_artist_replay_cache();
        let mut state = self.state.borrow_mut();
        state.replay = Default::default();
        state.replay_periods.clear();
        state.replay_story = None;
        state.playback.listening.forget_replay();
    }

    pub(in crate::app) fn show_replay(self: &Rc<Self>, period: ReplayPeriod, generation: u64) {
        self.flush_unsaved_replay();
        let now = local_now();
        let today = now.date();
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
            let story =
                (data.year.zip(data.summary.as_ref())).map(|((year, months), summary)| Story {
                    year,
                    summary: summary.clone(),
                    months,
                });
            let mut state = app.state.borrow_mut();
            state.replay_periods = if empty {
                Vec::new()
            } else {
                std::mem::take(&mut data.periods)
            };
            state.replay_story = story;
            drop(state);
            app.show_replay_periods(period);
            app.apply_replay_extras(empty, &data);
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
        });
    }

    fn apply_replay_extras(&self, empty: bool, data: &ReplayData) {
        let ui = self.ui();
        let extras = ui.global::<ReplayExtras>();
        extras.set_empty(empty);
        extras.set_empty_message(tr!("Play some music and your Replay builds here.").into());

        let calendar = (data.days.as_ref())
            .and_then(|(month, mins)| calendar_grid(*month, mins));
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

    /// Tells the year shown, its artwork loading behind.
    pub(in crate::app) fn open_replay_story(self: &Rc<Self>) {
        let state = self.state.borrow();
        let Some(Story {
            year,
            summary,
            months,
        }) = &state.replay_story
        else {
            return;
        };
        let year = *year;
        let rows = |rows: Vec<(&str, String)>| {
            let rows: Vec<StoryRow> = (rows.into_iter())
                .take(LISTED)
                .map(|(title, subtitle)| StoryRow {
                    title: title.into(),
                    subtitle: subtitle.into(),
                    art: Image::default(),
                })
                .collect();
            ModelRc::new(VecModel::from(rows))
        };
        let cards = |cards: &[api::Card]| {
            rows(
                (cards.iter())
                    .map(|card| (card.title.as_str(), card.subtitle.clone()))
                    .collect(),
            )
        };
        let (best, best_minutes) = best_month(months);
        let shares: Vec<f32> = (months.iter())
            .map(|&m| m as f32 / best_minutes.max(1) as f32)
            .collect();
        let pages: Vec<SharedString> = (story_pages(summary, months).into_iter())
            .map(Into::into)
            .collect();
        let ui = self.ui();
        let story = ui.global::<ReplayStory>();
        story.set_year(year);
        story.set_pages(ModelRc::new(VecModel::from(pages)));
        story.set_minutes(i32::try_from(summary.minutes).unwrap_or(i32::MAX));
        story.set_plays(api::plays(summary.plays).into());
        story.set_top_plays(api::plays(summary.top_song_plays.into()).into());
        story.set_songs(rows(
            (summary.songs.iter())
                .map(|t| (t.title.as_str(), t.artist_names()))
                .collect(),
        ));
        story.set_artists(cards(&summary.artists));
        story.set_albums(cards(&summary.albums));
        story.set_months(ModelRc::new(VecModel::from(shares)));
        story.set_best_month(best as i32);
        story.set_best_name(month_name(best as u8 + 1).into());
        story.set_best_minutes(trn!("{n} minute", "{n} minutes", best_minutes).into());
        story.set_cover(Image::default());
        story.set_backdrop(Image::default());
        story.set_open(true);
        drop(state);
        self.load_replay_story_art();
    }

    /// Loaded again when the window shows, as hiding drops it.
    pub(in crate::app) fn load_replay_story_art(self: &Rc<Self>) {
        if self.art_hidden.get() {
            return;
        }
        let (year, songs, albums) = {
            let state = self.state.borrow();
            let Some(Story { year, summary, .. }) = &state.replay_story else {
                return;
            };
            let songs: Vec<_> = (summary.songs.iter().take(LISTED))
                .map(|t| (t.title.clone(), t.thumb.clone()))
                .collect();
            let albums: Vec<_> = (summary.albums.iter().take(LISTED))
                .map(|card| (card.title.clone(), card.thumb.clone()))
                .collect();
            (*year, songs, albums)
        };
        if let Some(url) = songs.first().and_then(|(_, url)| url.clone()) {
            self.load_story_art(year, Some(url.clone()), images::HEADER, |story, cover| {
                story.set_cover(cover);
            });
            self.load_story_art(year, Some(url.clone()), images::PLAYER, move |story, _| {
                let backdrop = images::backdrop(&url, images::PLAYER);
                story.set_backdrop(backdrop.unwrap_or_default());
            });
        }
        for (i, (title, url)) in songs.into_iter().enumerate() {
            self.load_story_art(year, url, images::ROW, move |story, art| {
                set_art(&story.get_songs(), i, &title, art);
            });
        }
        for (i, (title, url)) in albums.into_iter().enumerate() {
            self.load_story_art(year, url, images::CARD, move |story, art| {
                set_art(&story.get_albums(), i, &title, art);
            });
        }
    }

    /// Loads `url` at `edge` for `apply` while the story of `year` is open.
    fn load_story_art(
        self: &Rc<Self>,
        year: i32,
        url: Option<String>,
        edge: u32,
        apply: impl FnOnce(&ReplayStory<'_>, Image) + 'static,
    ) {
        let open = move |app: &Rc<Self>| {
            if app.art_hidden.get() {
                return false;
            }
            let ui = app.ui();
            let story = ui.global::<ReplayStory>();
            story.get_open() && story.get_year() == year
        };
        self.load_image_while(url, edge, open, move |app, image| {
            if open(app) {
                apply(&app.ui().global::<ReplayStory>(), image);
            }
        });
    }

    pub(in crate::app) fn save_replay_card(self: &Rc<Self>) {
        let year = self.ui().global::<ReplayStory>().get_year();
        self.save_card(format!("{}.png", tr!("Replay {}", year)), Self::replay_card);
    }

    pub(in crate::app) fn copy_replay_card(self: &Rc<Self>) {
        self.copy_card(self.replay_card());
    }

    fn replay_card(self: &Rc<Self>) -> Option<Picture> {
        let ui = self.ui();
        let story = ui.global::<ReplayStory>();
        // Gone while the save dialog was open.
        if !story.get_open() {
            return None;
        }
        self.draw_card(ReplayCardWindow::new(), |card| {
            card.set_year(story.get_year());
            card.set_minutes(story.get_minutes());
            card.set_plays(story.get_plays());
            card.set_song(story.get_songs().row_data(0).unwrap_or_default());
            card.set_cover(story.get_cover());
            let artist = story.get_artists().row_data(0);
            card.set_artist(artist.map(|a| a.title).unwrap_or_default());
            card.set_backdrop(story.get_backdrop());
        })
    }

    /// Lets go of the story's lists and artwork once it has gone.
    pub(in crate::app) fn replay_story_closed(&self) {
        let ui = self.ui();
        let story = ui.global::<ReplayStory>();
        story.set_pages(ModelRc::default());
        story.set_songs(ModelRc::default());
        story.set_artists(ModelRc::default());
        story.set_albums(ModelRc::default());
        story.set_months(ModelRc::default());
        story.set_cover(Image::default());
        story.set_backdrop(Image::default());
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

    /// On exit, on the UI thread, after any save still running.
    pub(in crate::app) fn save_replay_now(&self) {
        self.replay_timer.stop();
        self.flush_unsaved_replay();
        if let Err(e) = Replay::save() {
            log::warn!("could not save Replay: {e}");
        }
    }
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
        let mon_choices =
            replay_choices(ReplayPeriod::Month(month_of_date(monday)), &replay, monday);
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
    fn story_tells_only_what_there_is() {
        let card = |id: &str| api::Card::bare(api::CardKind::Artist, id, id);
        let song = |id: &str| api::Track {
            id: id.into(),
            ..Default::default()
        };
        let mut summary = Summary {
            minutes: 3,
            plays: 1,
            songs: vec![song("a")],
            top_song_plays: 1,
            ..Default::default()
        };
        let mut months = [0; 12];
        months[4] = 3;
        assert_eq!(
            story_pages(&summary, &months),
            ["minutes", "top-song", "month", "summary"]
        );
        summary.songs.push(song("b"));
        summary.artists = vec![card("x"), card("y")];
        summary.albums = vec![card("z")];
        assert_eq!(
            story_pages(&summary, &months),
            [
                "minutes", "top-song", "songs", "artist", "artists", "albums", "month", "summary"
            ]
        );
        assert_eq!(story_pages(&Summary::default(), &[0; 12]), ["summary"]);
    }

    #[test]
    fn best_month_is_the_earliest_of_a_tie() {
        let mut months = [0; 12];
        assert_eq!(best_month(&months), (0, 0));
        months[2] = 40;
        months[7] = 40;
        months[9] = 12;
        assert_eq!(best_month(&months), (2, 40));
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
