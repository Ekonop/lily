//! The lyrics panel: lyrics kept for the songs played lately and fetched
//! ahead for the next, the line and words being sung, and the lyrics hub's
//! pass.

use std::{
    borrow::Borrow,
    collections::{HashMap, HashSet, VecDeque},
    ops::Range,
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant},
};

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use tokio::task::AbortHandle;

use super::super::{App, TICK, window};
use crate::{
    AppWindow, LyricLine, LyricShare, LyricWord, LyricsClock, LyricsExtras,
    api::{
        self, Track,
        lyrics::{Source, hub, is_break, picked},
    },
    downloads,
    i18n::tr,
    local::cache::LocalCache,
    lru::LruCache,
    lyrics_cache, lyrics_pass,
    platform::romanise,
    settings::{self, Pick},
};

/// Songs whose lyrics stay in RAM, evicting the least recently used past this cap.
const CACHE_LIMIT: usize = 10;
/// Floor for single-shot waits so clock jitter before a line never busy-spins.
const MIN_LYRIC_WAIT: Duration = Duration::from_millis(10);

/// Every source's lyrics `Api::lyrics` found for a song, its choice first;
/// empty for none.
type Found = Vec<Rc<api::Lyrics>>;

/// Sung spans kept for Automix, with whether they came from a source guess and exact word ends.
#[derive(Clone, Debug, PartialEq)]
pub(in crate::app) struct FoundSung {
    pub(in crate::app) spans: Vec<Range<f64>>,
    pub(in crate::app) guess: bool,
    pub(in crate::app) exact_ends: Option<Vec<bool>>,
}

struct FetchedLyrics {
    found: api::lyrics::Found,
    record: Option<(Source, String)>,
    saved_to_download: bool,
    from_cache: bool,
}

impl FetchedLyrics {
    /// Lyrics read back from disk, which need no copy beside a download.
    fn local(lyrics: Vec<api::Lyrics>, whole: bool) -> Self {
        Self {
            found: api::lyrics::Found {
                lyrics,
                whole,
                provisional: false,
            },
            record: None,
            saved_to_download: true,
            from_cache: true,
        }
    }
}

/// How long until the next line starts, when that lands before the next tick.
fn lyric_timer_wait(
    next_start: Option<f64>,
    position: f64,
    speed: f64,
    playing: bool,
) -> Option<Duration> {
    if !playing || !speed.is_finite() || speed <= 0.0 {
        return None;
    }
    let wait = (next_start? - position) / speed;
    (wait > 0.0 && wait < TICK.as_secs_f64())
        .then(|| Duration::from_secs_f64(wait).max(MIN_LYRIC_WAIT))
}

#[derive(Clone)]
struct Cached {
    found: Found,
    whole: bool,
    record: Option<(Source, String)>,
}

impl Cached {
    fn matches_record(&self, pick: &Pick) -> bool {
        pick.matches_record(self.record.as_ref())
    }
}

/// A source's name as shown: sites keep their own names, captions are translated.
fn source_display_name(source: Source) -> &'static str {
    match source {
        Source::Captions => tr!("YouTube captions"),
        _ => source.name(),
    }
}

fn picked_source_label(source: Option<Source>) -> SharedString {
    source.map_or_else(SharedString::new, |s| source_display_name(s).into())
}

/// The song the lyrics controls act on: the one shown, else the playing one
/// while its provisional lyrics are up.
fn active_song_id<'a>(
    shown_for: Option<&'a str>,
    current: Option<&'a Track>,
    has_found: bool,
) -> Option<&'a str> {
    shown_for.or_else(|| current.filter(|_| has_found).map(|t| t.id.as_str()))
}

/// The search result picked by hand for `track`, never asked for a private one.
fn wanted_record(track: &Track, pick: &Pick) -> Option<(Source, String)> {
    can_search_track(track)
        .then(|| pick.source.zip(pick.record.clone()))
        .flatten()
}

/// Drops the lyrics kept beside a download or a matched local file.
fn remove_sidecar_lyrics(id: &str) {
    downloads::remove_lyrics(id);
    if let Some(path) = LocalCache::default().lyrics_path(id) {
        let _ = std::fs::remove_file(path);
    }
}

async fn read_lyrics_cache(id: String) -> Option<lyrics_cache::CachedLyrics> {
    tokio::task::spawn_blocking(move || lyrics_cache::get(&id))
        .await
        .ok()
        .flatten()
}

/// Saves lyrics every source was asked for; uploads and episodes have none to keep.
fn cache_found(track: &Track, found: &api::lyrics::Found, cache_gen: u64) {
    if found.provisional || track.upload || track.is_episode() {
        return;
    }
    let (id, lyrics, whole) = (track.id.clone(), found.lyrics.clone(), found.whole);
    tokio::task::spawn_blocking(move || lyrics_cache::put(&id, &lyrics, whole, cache_gen));
}

/// Fetches a search result picked by hand, saving it tagged with its record.
async fn fetch_record_lyrics(
    id: String,
    source: Source,
    record: String,
    cache_gen: u64,
) -> Vec<api::Lyrics> {
    let lyrics = Vec::from_iter(api::lyrics::search::by_record(&record, source).await);
    if !lyrics.is_empty() {
        let save_lyrics = lyrics.clone();
        tokio::task::spawn_blocking(move || {
            lyrics_cache::put_record(&id, source, &record, &save_lyrics, cache_gen);
        });
    }
    lyrics
}

struct ExtrasSync {
    names: Vec<SharedString>,
    index: i32,
    tenths: i8,
    offset: f64,
    can_search: bool,
    has_record: bool,
    picked_source: SharedString,
}

/// The picker's state for the active song, and its lyrics as picked.
fn sync_found(
    shown_for: Option<&str>,
    current: Option<&Track>,
    picks: &settings::LyricsPicks,
    found: &[Rc<api::Lyrics>],
) -> (ExtrasSync, Option<Rc<api::Lyrics>>) {
    let id = active_song_id(shown_for, current, !found.is_empty());
    let can_search =
        id.is_some_and(|id| current.is_some_and(|t| t.id.as_str() == id && can_search_track(t)));
    let pick = id.map(|id| picks.get(id)).unwrap_or_default();
    let sources = sources(found);
    let index = source_index(&sources, pick.source);
    let names: Vec<SharedString> = sources
        .iter()
        .map(|&s| source_display_name(s).into())
        .collect();
    let shown = picked(found, pick.source, &pick.wrong).cloned();
    let pick = match shown.as_ref() {
        Some(l) => pick.applied_to(Source::of(l)),
        None => pick,
    };
    let sync = ExtrasSync {
        names,
        index,
        tenths: pick.tenths,
        offset: pick.seconds(),
        can_search,
        has_record: pick.record.is_some(),
        picked_source: picked_source_label(pick.source),
    };
    (sync, shown)
}

/// Only public YouTube songs are searched by hand, so a private one's name never leaves the PC.
fn can_search_track(track: &Track) -> bool {
    api::is_video_id(&track.id) && !track.upload && !track.is_episode()
}

/// Provisional lyrics and an empty answer for a picked record are asked again next time.
fn should_keep_lyrics(
    provisional: bool,
    record: Option<&(Source, String)>,
    lyrics: &[api::Lyrics],
) -> bool {
    !provisional && (record.is_none() || !lyrics.is_empty())
}

/// `lyrics` with censored words filled or not as set, copied only when that differs.
fn apply_censored_setting(lyrics: Rc<api::Lyrics>, fill: bool) -> Rc<api::Lyrics> {
    if lyrics.filled != fill && !lyrics.refills.is_empty() {
        Rc::new(lyrics.filling(fill))
    } else {
        lyrics
    }
}

/// A line's words to light one by one; a right-to-left line lights up whole,
/// as its words, laid out one by one, would run backwards.
fn word_model(line: &str, words: &[api::lyrics::Word]) -> ModelRc<LyricWord> {
    if words.is_empty() || romanise::right_to_left(line) {
        return ModelRc::default();
    }
    ModelRc::new(VecModel::from_iter(words.iter().map(|word| LyricWord {
        text: word.text(line).into(),
        start: word.start,
        end: word.end,
    })))
}

/// Whether most lines with a letter start in a right-to-left script, so the
/// panel lays them out from the right.
fn reads_right_to_left<S: AsRef<str>>(lines: impl IntoIterator<Item = S>) -> bool {
    let (mut lettered, mut rtl) = (0usize, 0usize);
    for line in lines {
        let line = line.as_ref();
        // from the first letter on, so `right_to_left` finds it at once
        if let Some(at) = line.find(char::is_alphabetic) {
            lettered += 1;
            rtl += usize::from(romanise::right_to_left(&line[at..]));
        }
    }
    rtl * 2 > lettered
}

/// The vote over the rows translation-only mode shows: each translation, or
/// the line where it has none.
pub(super) fn translation_reads_right_to_left(lines: &[String], translations: &[String]) -> bool {
    reads_right_to_left(lines.iter().enumerate().map(|(i, line)| {
        translations
            .get(i)
            .filter(|t| !t.is_empty())
            .unwrap_or(line)
    }))
}

/// Seconds a break must last for dots, as many files put a brief blank line
/// between verses.
const MIN_INTERLUDE: f64 = 4.0;

/// Synced break `i`'s span to the next line, when long enough to count out
/// with dots.
fn interlude(lyrics: &api::Lyrics, i: usize) -> Option<(f32, f32)> {
    let background = lyrics.background.get(i).map_or("", String::as_str);
    let start = *lyrics.starts.get(i)?;
    if !lyrics.is_synced() || !is_break(&lyrics.lines[i]) || !is_break(background) {
        return None;
    }
    let end = lyrics
        .starts
        .get(i + 1)
        .copied()
        .unwrap_or_else(|| lyrics.line_end(i));
    (end - start >= MIN_INTERLUDE).then_some((start as f32, end as f32))
}

/// The word timing of line `i`, none unless the lyrics are timed by word.
fn line_words(lyrics: &api::Lyrics, i: usize) -> &[api::lyrics::Word] {
    if lyrics.is_word_synced() {
        lyrics.words.get(i).map_or(&[][..], Vec::as_slice)
    } else {
        &[]
    }
}

#[derive(Debug, PartialEq, Eq)]
enum SourcePickAction {
    NoOp,
    ShowCached(Pick),
    Refetch(Pick),
}

/// Whether picking a source changes nothing, shows lyrics already found, or
/// needs a fresh fetch, as leaving a picked record does.
fn plan_source_pick(
    mut pick: Pick,
    available: &[Source],
    index: i32,
    had_record_cache: bool,
) -> SourcePickAction {
    let target = if index < 0 {
        None
    } else {
        let Some(&source) = usize::try_from(index).ok().and_then(|i| available.get(i)) else {
            return SourcePickAction::NoOp;
        };
        Some(source)
    };
    if pick.source == target && (target.is_some() || (!had_record_cache && pick.record.is_none())) {
        return SourcePickAction::NoOp;
    }
    let leaving_record = pick.record.is_some() || had_record_cache;
    pick.source = target;
    pick.tenths = 0;
    pick.record = None;
    if leaving_record {
        SourcePickAction::Refetch(pick)
    } else {
        SourcePickAction::ShowCached(pick)
    }
}

/// Checks the hub pass when word timing is missing (except whole cache hits) or on live renewal.
fn should_check_lyrics_pass(
    hub_eligible: bool,
    from_cache: bool,
    whole: bool,
    found: &[Rc<api::Lyrics>],
    renew_pass: bool,
) -> bool {
    if !hub_eligible {
        return false;
    }
    if !from_cache && renew_pass {
        return true;
    }
    let needs_words = !found.iter().any(|l| l.is_word_synced());
    needs_words && (!from_cache || !whole)
}

/// Partition index (`starts[..idx] <= position < starts[idx..]`) with O(1) cursor fast path.
fn find_lyric_line(starts: &[f64], position: f64, last_line: i32) -> usize {
    if let Some(prev_idx) = last_line
        .checked_add(1)
        .and_then(|v| usize::try_from(v).ok())
        && prev_idx <= starts.len()
    {
        if (prev_idx == 0 || starts[prev_idx - 1] <= position)
            && (prev_idx == starts.len() || starts[prev_idx] > position)
        {
            return prev_idx;
        }
        let next_idx = prev_idx + 1;
        if next_idx <= starts.len()
            && starts[next_idx - 1] <= position
            && (next_idx == starts.len() || starts[next_idx] > position)
        {
            return next_idx;
        }
    }
    starts.partition_point(|&start| start <= position)
}

/// Drift-gates `LyricsClock` updates: pushes on line/rate/until changes, once on passing `until`
/// so Slint stops its 60 Hz fill timer, or when active playback drifts past 25 ms.
fn should_push_clock(
    last: Option<(Instant, f64, f32, f32)>,
    line_changed: bool,
    now: Instant,
    position: f64,
    rate: f32,
    until: f32,
) -> bool {
    if line_changed {
        return true;
    }
    let Some((pushed_at, pushed_pos, pushed_rate, pushed_until)) = last else {
        return true;
    };
    if pushed_rate != rate || pushed_until != until {
        return true;
    }
    let until_f64 = f64::from(until);
    if position >= until_f64 {
        return pushed_pos < until_f64;
    }
    if pushed_pos >= until_f64 {
        return true;
    }
    let predicted =
        pushed_pos + now.saturating_duration_since(pushed_at).as_secs_f64() * f64::from(rate);
    (predicted - position).abs() > 0.025
}

pub(in crate::app) struct Lyrics {
    /// The song whose lyrics are shown or loading.
    shown_for: Option<String>,
    pub(in crate::app) shown: Rc<api::Lyrics>,
    /// The shown song's, which the source picker offers.
    found: Found,
    /// Seconds the shown lyrics are moved later, earlier below zero.
    pub(in crate::app) offset: f64,
    /// With whether every source was asked, and the record picked by hand, if any.
    cache: LruCache<String, Cached>,
    fetching: HashMap<String, (u64, Instant, AbortHandle)>,
    fetch_gen: u64,
    pub(in crate::app) picks: settings::LyricsPicks,
    /// Downloads whose lyrics are to be kept, looked up one at a time so a
    /// playlist's don't crowd the hub.
    keep_queue: VecDeque<Track>,
    keeping: Option<(String, AbortHandle)>,
    /// The shown lyrics' translation and romanisation, where they lack them.
    pub(in crate::app) made: super::lyric_extras::Made,
    /// Active line index last pushed to the UI (`-1` before the first line / reset).
    last_line: i32,
    /// Cached end of word/interlude filling for `last_line`.
    last_line_until: Option<f32>,
    /// Last `LyricsClock` anchor `(wall_time, position, rate, until)` for drift gating.
    last_clock: Option<(Instant, f64, f32, f32)>,
}

impl Default for Lyrics {
    fn default() -> Self {
        Self {
            shown_for: None,
            shown: Rc::default(),
            found: Vec::new(),
            offset: 0.0,
            cache: LruCache::new(CACHE_LIMIT),
            fetching: HashMap::new(),
            fetch_gen: 0,
            picks: settings::LyricsPicks::default(),
            keep_queue: VecDeque::new(),
            keeping: None,
            made: super::lyric_extras::Made::default(),
            last_line: -1,
            last_line_until: None,
            last_clock: None,
        }
    }
}

impl Lyrics {
    pub(in crate::app) fn load() -> Self {
        Self {
            picks: settings::LyricsPicks::load(),
            ..Self::default()
        }
    }

    /// Takes restored picks, dropping lookups made for the old ones; downloads
    /// waiting for lyrics stay queued.
    pub(in crate::app) fn restore_picks(&mut self, mut picks: settings::LyricsPicks) {
        for (_, (_, _, handle)) in self.fetching.drain() {
            handle.abort();
        }
        self.forget_cached();
        picks.continue_from(&self.picks);
        self.picks = picks;
    }

    /// Drops the lyrics kept in RAM, as once their disk copies are cleared;
    /// those on screen stay.
    pub(in crate::app) fn forget_cached(&mut self) {
        self.cache.clear();
    }

    /// `id`'s sung detail by the lyrics kept for its pick, `None` if none are kept.
    pub(in crate::app) fn sung_detail(&self, id: &str) -> Option<Option<FoundSung>> {
        let pick = self.picks.get(id);
        let cached = self.cache.peek(id).filter(|c| c.matches_record(&pick))?;
        Some(sung_detail_as_picked(&cached.found, pick))
    }

    /// Seconds the shown lyrics are moved later: the song's own timing plus
    /// `every_song`'s, in tenths.
    pub(in crate::app) fn shift(&self, every_song: i8) -> f64 {
        self.offset + f64::from(every_song) / 10.0
    }

    /// The song's `position` in the shown lyrics' time; a millisecond over,
    /// as a line's start moved by the offset and back can round under it.
    pub(in crate::app) fn time(&self, position: f64, every_song: i8) -> f64 {
        position - self.shift(every_song) + 0.001
    }

    pub(in crate::app) fn is_shown_for(&self, id: &str) -> bool {
        self.shown_for.as_deref() == Some(id)
    }

    pub(in crate::app) fn is_fetching(&self, id: &str) -> bool {
        self.fetching.contains_key(id)
    }

    pub(in crate::app) fn has_cached(&self, id: &str) -> bool {
        let pick = self.picks.get(id);
        self.cache.peek(id).is_some_and(|c| c.matches_record(&pick))
    }

    fn whole_cached(&self, id: &str) -> Option<&Cached> {
        let pick = self.picks.get(id);
        self.cache
            .peek(id)
            .filter(|c| c.whole && c.matches_record(&pick))
    }

    fn active_song_id<'a>(&'a self, current: Option<&'a Track>) -> Option<&'a str> {
        active_song_id(self.shown_for.as_deref(), current, !self.found.is_empty())
    }

    /// Ends `id`'s fetch if it is still the one at `generation`, so a
    /// cancelled or superseded one is dropped.
    fn take_matching_fetch(&mut self, id: &str, generation: u64) -> bool {
        let Some(&(g, _, _)) = self.fetching.get(id) else {
            return false;
        };
        if g != generation {
            return false;
        }
        self.fetching.remove(id);
        true
    }

    /// Forgets `id`'s lyrics so a fresh fetch replaces them; returns it if still playing.
    fn reset_for_refetch(
        &mut self,
        id: &str,
        sung_spans: &mut HashMap<String, Option<FoundSung>>,
        current: Option<&Track>,
    ) -> Option<Track> {
        self.cache.remove(id);
        if let Some((_, _, handle)) = self.fetching.remove(id) {
            handle.abort();
        }
        sung_spans.remove(id);
        let track = current.filter(|t| t.id == id).cloned();
        self.shown = Rc::default();
        self.found.clear();
        self.offset = 0.0;
        self.made.forget();
        self.reset_cursor();
        self.shown_for = track.as_ref().map(|t| t.id.clone());
        track
    }

    fn reset_cursor(&mut self) {
        self.last_line = -1;
        self.last_line_until = None;
        self.last_clock = None;
    }

    /// Songs looked up without the hub's pass went without its lyrics, so
    /// those cached partly go and the song shown is returned to ask again.
    fn plan_pass_refetch(
        &mut self,
        current: Option<&Track>,
        visible: bool,
        loading: bool,
        missed_since: impl FnOnce(Instant) -> bool,
    ) -> Option<Track> {
        self.cache.retain(|_, cached| cached.whole);
        let track = current
            .filter(|t| {
                self.shown_for.as_ref() == Some(&t.id)
                    || (visible && self.shown_for.is_none() && !loading)
            })
            .cloned();
        let Some(track) = track else {
            if !visible {
                self.shown_for = None;
            }
            return None;
        };
        if let Some(&(_, started_at, _)) = self.fetching.get(&track.id) {
            if !missed_since(started_at) {
                return None;
            }
            if let Some((_, _, handle)) = self.fetching.remove(&track.id) {
                handle.abort();
            }
        } else {
            // already-whole matching entries stayed in cache and need no refetch
            let needs_refetch = self.shown_for.is_none() || self.whole_cached(&track.id).is_none();
            if !needs_refetch {
                return None;
            }
        }
        if !visible {
            self.shown_for = None;
            return None;
        }
        self.shown_for = Some(track.id.clone());
        Some(track)
    }

    /// The song whose lyrics are shown; none for a message.
    pub(in crate::app) fn shown_song(&self) -> Option<&str> {
        self.shown_for.as_deref().filter(|_| !self.found.is_empty())
    }
}

/// Merges embedded file lyrics with fetched sources; synced always wins over plain.
pub(in crate::app) fn merge_embedded_lyrics(
    mut found: Vec<api::Lyrics>,
    embedded: Option<api::Lyrics>,
) -> Vec<api::Lyrics> {
    let Some(file_lyrics) = embedded else {
        return found;
    };
    found.retain(|l| l.source != api::lyrics::FROM_FILE);
    if found.is_empty() || (file_lyrics.is_synced() && !found[0].is_synced()) {
        found.insert(0, file_lyrics);
    } else {
        found.push(file_lyrics);
    }
    found
}

/// The sources `found` holds, in the order the picker lists them.
fn sources(found: &[Rc<api::Lyrics>]) -> Vec<Source> {
    let mut sources: Vec<Source> = found.iter().filter_map(|l| Source::of(l)).collect();
    sources.sort_unstable();
    sources
}

/// `picked`'s place among `sources`, -1 for none.
fn source_index(sources: &[Source], picked: Option<Source>) -> i32 {
    (picked.and_then(|picked| sources.iter().position(|&s| s == picked))).map_or(-1, |i| i as i32)
}

/// Where `found`'s lyrics as picked are sung, moved as they are by hand, with exact-end flags.
pub(in crate::app) fn sung_detail_as_picked<L: Borrow<api::Lyrics>>(
    found: &[L],
    pick: Pick,
) -> Option<FoundSung> {
    let lyrics = L::borrow(picked(found, pick.source, &pick.wrong)?);
    let by = pick.applied_to(Source::of(lyrics)).seconds();
    let detail = lyrics.sung_detail()?;
    let spans = shifted(detail.spans, by);
    let exact_ends =
        crate::audio::Sung::normalised_exact_ends(Some(detail.exact_ends), spans.len());
    Some(FoundSung {
        spans,
        guess: false,
        exact_ends,
    })
}

pub(in crate::app) fn shifted(mut spans: Vec<Range<f64>>, by: f64) -> Vec<Range<f64>> {
    for span in &mut spans {
        *span = span.start + by..span.end + by;
    }
    spans
}

/// Known duration in seconds from active playback, prefetched streams or downloads.
fn known_duration(state: &crate::app::State, track: &Track) -> Option<f64> {
    if track.duration.is_some() {
        return None;
    }
    let current = state
        .queue
        .current()
        .filter(|c| c.id == track.id)
        .and_then(|_| (state.playback.duration > 0.0).then_some(state.playback.duration));
    current
        .or_else(|| {
            state
                .playback
                .playing
                .as_ref()
                .filter(|(id, ..)| *id == track.id)
                .and_then(|(_, stream, _)| stream.duration)
        })
        .or_else(|| {
            state
                .playback
                .queued
                .as_ref()
                .filter(|(id, ..)| *id == track.id)
                .and_then(|(_, stream, _)| stream.duration)
        })
        .or_else(|| {
            state
                .playback
                .prefetched
                .get(&track.id)
                .and_then(|(stream, _)| stream.duration)
        })
        .or_else(|| state.downloads.duration(&track.id))
}

/// The lyrics hub's pass being checked for, one check at a time.
pub(in crate::app) enum PassCheck {
    /// Held for its WebView2, which dropping closes.
    Running { _check: lyrics_pass::Check },
    /// Its WebView2 being made, which sign-in waits out.
    Starting,
    /// Its WebView2 closing, or its pass verified.
    Verifying { recheck: bool },
}

impl App {
    /// The playing song, if its lyrics may be searched for by hand.
    pub(in crate::app) fn searchable_current_track(&self) -> Option<Track> {
        self.state
            .borrow()
            .queue
            .current()
            .filter(|t| can_search_track(t))
            .cloned()
    }

    /// Whether lyrics are on screen and the window can be seen.
    pub(in crate::app) fn lyrics_visible(&self, ui: &AppWindow) -> bool {
        ui.get_lyrics_shown() && window::is_shown(ui)
    }

    /// Loads and lights the current song's lyrics once the window is shown again.
    pub(in crate::app) fn restore_lyrics(self: &Rc<Self>) {
        let ui = self.ui();
        if !self.lyrics_visible(&ui) {
            return;
        }
        self.load_lyrics();
        self.state.borrow_mut().lyrics.last_clock = None;
        self.show_lyric_line(f64::from(ui.get_np_position()));
    }

    /// Shows the playing song's lyrics, unless they are shown or loading.
    pub(in crate::app) fn load_lyrics(self: &Rc<Self>) {
        if !self.lyrics_visible(&self.ui()) {
            return;
        }
        let mut guard = self.state.borrow_mut();
        let state = &mut *guard;
        let lyrics = &mut state.lyrics;
        // Re-anchor `LyricsClock` whenever the panel or full player reopens.
        lyrics.last_clock = None;
        let Some(track) = state.queue.current() else {
            drop(guard);
            // The same song played again then loads afresh.
            self.close_lyrics_search();
            self.leave_lyrics();
            self.show_message(tr!("Play something to see its lyrics."));
            return;
        };
        if lyrics.shown_for.as_ref() == Some(&track.id) {
            return;
        }
        let pick = lyrics.picks.get(&track.id);
        lyrics.shown_for = Some(track.id.clone());
        if let Some(cached) = lyrics.cache.get(&track.id)
            && cached.matches_record(&pick)
        {
            let found = cached.found.clone();
            drop(guard);
            self.show_found(found);
            return;
        }
        // one fetched ahead shows once it lands, and provisional lyrics stay up while refetching
        let fetch = (!lyrics.fetching.contains_key(&track.id)).then(|| track.clone());
        let keep_showing = !lyrics.found.is_empty();
        drop(guard);
        if !keep_showing {
            self.ui().set_lyrics_loading(true);
        }
        if let Some(track) = fetch {
            self.fetch_lyrics(track);
        }
    }

    /// Stops fetching the song left's lyrics, so skipping through songs asks
    /// the sites for none of them.
    pub(in crate::app) fn leave_lyrics(&self) {
        // Its line was the song left's.
        self.lyric_timer.stop();
        self.cancel_lyric_picking();
        {
            let mut state = self.state.borrow_mut();
            let lyrics = &mut state.lyrics;
            if let Some((_, _, handle)) = lyrics
                .shown_for
                .take()
                .and_then(|id| lyrics.fetching.remove(&id))
            {
                handle.abort();
            }
            lyrics.shown = Rc::default();
            lyrics.found.clear();
            lyrics.offset = 0.0;
            lyrics.made.forget();
            lyrics.reset_cursor();
        }
        let ui = self.ui();
        ui.set_lyrics(ModelRc::default());
        ui.set_lyrics_current(-1);
        ui.set_lyrics_source(SharedString::default());
        ui.set_lyrics_synced(false);
        ui.global::<LyricShare>().set_available(false);
        let extras = ui.global::<LyricsExtras>();
        extras.set_has_translation(false);
        extras.set_has_romanisation(false);
        extras.set_can_report_wrong(false);
        extras.set_machine_translated(false);
        extras.set_can_search(false);
        extras.set_has_record(false);
        extras.set_sources(ModelRc::default());
        extras.set_source(-1);
        extras.set_picked_source(SharedString::new());
        extras.set_offset(0);
    }

    /// Fetches the next song's lyrics while lyrics are on screen, so they show
    /// as it starts. A music video is left for its song version, which plays
    /// instead.
    pub(in crate::app) fn prefetch_lyrics(self: &Rc<Self>) {
        if !self.lyrics_visible(&self.ui()) {
            return;
        }
        let next = {
            let state = self.state.borrow();
            let lyrics = &state.lyrics;
            state
                .queue
                .peek_next()
                .filter(|t| {
                    !t.video
                        && !t.is_episode()
                        && !lyrics.has_cached(&t.id)
                        && !lyrics.fetching.contains_key(&t.id)
                })
                .cloned()
        };
        if let Some(next) = next {
            self.fetch_lyrics(next);
        }
    }

    /// A local file's own tags, a download's saved lyrics, or a matched file's cache come first.
    fn fetch_lyrics(self: &Rc<Self>, track: Track) {
        self.fetch_lyrics_with(track, false);
    }

    fn fetch_lyrics_with(self: &Rc<Self>, track: Track, drop_saved: bool) {
        let api = self.api.clone();
        let id = track.id.clone();
        let matched = self.matched_local_file(&track);
        let (track, downloaded, pick) = {
            let mut state = self.state.borrow_mut();
            let known = known_duration(&state, &track);
            let mut pick = state.lyrics.picks.get(&id);
            // A private track is never searched, so a restored record for it would never match.
            if pick.record.is_some() && !can_search_track(&track) {
                pick.record = None;
                state.lyrics.picks.set(&id, pick.clone());
            }
            (
                api::with_known_duration(track, known),
                state.downloads.contains(&id),
                pick,
            )
        };
        let wanted_record = wanted_record(&track, &pick);
        let Pick {
            source: picked_source,
            wrong,
            ..
        } = pick;
        let cache_gen = if drop_saved {
            lyrics_cache::invalidate(&id)
        } else {
            lyrics_cache::generation()
        };
        let hub_available = hub::has_pass() && !crate::http::held(hub::HOST);
        let hub_eligible = wanted_record.is_none()
            && api::is_video_id(&track.id)
            && !track.is_local()
            && !track.upload
            && !track.is_episode()
            && !track.video;
        let work = async move {
            if !api::is_video_id(&track.id) {
                let path = PathBuf::from(&track.id);
                let lyrics = if crate::local::owns(&path) {
                    tokio::task::spawn_blocking(move || crate::local::lyrics(&path))
                        .await
                        .ok()
                        .flatten()
                } else {
                    None
                };
                return Ok(FetchedLyrics::local(Vec::from_iter(lyrics), true));
            }
            if drop_saved {
                let id_rm = track.id.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    lyrics_cache::remove_if_current(&id_rm, cache_gen, || {
                        remove_sidecar_lyrics(&id_rm);
                    });
                })
                .await;
            }
            // read embedded tags off-thread for normal lookups on a matched local file
            let embedded = if wanted_record.is_none() {
                match matched.clone() {
                    Some(path) if crate::local::owns(&path) => {
                        tokio::task::spawn_blocking(move || crate::local::lyrics(&path))
                            .await
                            .ok()
                            .flatten()
                    }
                    _ => None,
                }
            } else {
                None
            };
            if !drop_saved
                && wanted_record.is_none()
                && downloaded
                && let Some(lyrics) = downloads::read_lyrics(track.id.clone()).await
                && picked(&lyrics, picked_source, &wrong).is_some()
            {
                let lyrics = merge_embedded_lyrics(lyrics, embedded);
                return Ok(FetchedLyrics::local(lyrics, true));
            }
            // only lyrics saved for the record wanted, or for none, will do
            let mut existing = Vec::new();
            if !drop_saved
                && !track.upload
                && !track.is_episode()
                && let Some(entry) = read_lyrics_cache(track.id.clone()).await
                && entry.record == wanted_record
            {
                let complete = entry.whole || !hub_available || track.video;
                let usable_hit = picked(&entry.lyrics, picked_source, &wrong).is_some();
                let confirmed_miss =
                    wanted_record.is_none() && entry.lyrics.is_empty() && wrong.is_empty();
                if complete && (usable_hit || confirmed_miss) {
                    let lyrics = merge_embedded_lyrics(entry.lyrics, embedded);
                    // copy a whole normal disk hit beside a download lacking saved lyrics
                    let saved_to_download = wanted_record.is_some() || !downloaded || !entry.whole;
                    return Ok(FetchedLyrics {
                        record: wanted_record,
                        saved_to_download,
                        ..FetchedLyrics::local(lyrics, entry.whole)
                    });
                }
                if wanted_record.is_none() {
                    existing = entry.lyrics;
                }
            }
            if let Some((source, record)) = wanted_record {
                let lyrics =
                    fetch_record_lyrics(track.id.clone(), source, record.clone(), cache_gen).await;
                return Ok(FetchedLyrics {
                    record: Some((source, record)),
                    from_cache: false,
                    ..FetchedLyrics::local(lyrics, true)
                });
            }
            match api.lyrics_with_existing(&track, existing, &wrong).await {
                Ok(mut found) => {
                    cache_found(&track, &found, cache_gen);
                    if !found.provisional && matched.is_some() && !found.lyrics.is_empty() {
                        let save_id = track.id.clone();
                        let save_lyrics = found.lyrics.clone();
                        tokio::task::spawn_blocking(move || {
                            let _ = lyrics_cache::if_current(&save_id, cache_gen, || {
                                LocalCache::default().keep_lyrics(&save_id, &save_lyrics);
                            });
                        });
                    }
                    found.lyrics = merge_embedded_lyrics(found.lyrics, embedded);
                    Ok(FetchedLyrics {
                        found,
                        record: None,
                        saved_to_download: false,
                        from_cache: false,
                    })
                }
                Err(err) => {
                    // Offline fallback for matched local files: cached lyrics, then embedded tags.
                    if matched.is_some() {
                        let id_read = track.id.clone();
                        let cached = tokio::task::spawn_blocking(move || {
                            LocalCache::default().read_lyrics(&id_read)
                        })
                        .await
                        .ok()
                        .flatten()
                        .filter(|l| picked(l, picked_source, &wrong).is_some())
                        .unwrap_or_default();
                        let merged = merge_embedded_lyrics(cached, embedded);
                        if !merged.is_empty() {
                            return Ok(FetchedLyrics::local(merged, false));
                        }
                    } else if let Some(file_lyrics) = embedded {
                        return Ok(FetchedLyrics::local(vec![file_lyrics], false));
                    }
                    Err(err)
                }
            }
        };
        let generation = {
            let mut state = self.state.borrow_mut();
            state.lyrics.fetch_gen = state.lyrics.fetch_gen.wrapping_add(1);
            state.lyrics.fetch_gen
        };
        let started_at = Instant::now();
        let handle = self.spawn(work, {
            let id = id.clone();
            move |app, result| app.lyrics_fetched(id, generation, cache_gen, hub_eligible, result)
        });
        if let Some((_, _, prev)) = self
            .state
            .borrow_mut()
            .lyrics
            .fetching
            .insert(id, (generation, started_at, handle))
        {
            prev.abort();
        }
    }

    /// Keeps a song just downloaded's lyrics beside it, from the panel's when
    /// it has them whole, else looked up in turn.
    pub(in crate::app) fn keep_download_lyrics(self: &Rc<Self>, track: Track) {
        let cached = {
            let state = self.state.borrow();
            state
                .lyrics
                .whole_cached(&track.id)
                .map(|c| c.found.clone())
        };
        match cached {
            Some(found) => self.keep_lyrics(&track.id, &found, true, lyrics_cache::generation()),
            None => {
                self.state.borrow_mut().lyrics.keep_queue.push_back(track);
                self.keep_next_lyrics();
            }
        }
    }

    /// Looks up the next waiting download's lyrics, unless one is under way
    /// or the hub can't be asked, as none would be whole without it.
    fn keep_next_lyrics(self: &Rc<Self>) {
        let hub = hub::has_pass() && !crate::http::held(hub::HOST);
        let track = {
            let mut guard = self.state.borrow_mut();
            let state = &mut *guard;
            let lyrics = &mut state.lyrics;
            if lyrics.keeping.is_some() {
                return;
            }
            // Episodes have none, and a record picked by hand is never kept beside a download.
            while let Some(front) = lyrics.keep_queue.front() {
                if front.is_episode()
                    || !state.downloads.contains(&front.id)
                    || lyrics.whole_cached(&front.id).is_some()
                    || lyrics.picks.get(&front.id).record_key().is_some()
                {
                    lyrics.keep_queue.pop_front();
                } else {
                    break;
                }
            }
            // Left waiting for the hub, which a pass or the next lookup resumes.
            match lyrics.keep_queue.front() {
                Some(t) if t.video || hub => lyrics.keep_queue.pop_front(),
                _ => None,
            }
        };
        let Some(track) = track else {
            return;
        };
        let track = {
            let state = self.state.borrow();
            let known = known_duration(&state, &track);
            api::with_known_duration(track, known)
        };
        let api = self.api.clone();
        let id = track.id.clone();
        let cache_gen = lyrics_cache::generation();
        let work = async move {
            let mut existing = Vec::new();
            if !track.upload
                && let Some(entry) = read_lyrics_cache(track.id.clone()).await
                && entry.record.is_none()
            {
                if entry.whole {
                    return Ok(api::lyrics::Found {
                        lyrics: entry.lyrics,
                        whole: true,
                        provisional: false,
                    });
                }
                existing = entry.lyrics;
            }
            let found = api
                .lyrics_with_existing(&track, existing, &HashSet::new())
                .await?;
            cache_found(&track, &found, cache_gen);
            Ok(found)
        };
        let handle = self.spawn(work, {
            let id = id.clone();
            move |app, result: api::Result<api::lyrics::Found>| {
                // One finished as it was aborted still lands, after the next began.
                let ours = (app.state.borrow_mut().lyrics.keeping)
                    .take_if(|(kept, _)| *kept == id)
                    .is_some();
                if !ours {
                    return;
                }
                if let Ok(found) = result
                    && !found.provisional
                {
                    app.keep_lyrics(&id, &found.lyrics, found.whole, cache_gen);
                }
                app.keep_next_lyrics();
            }
        });
        self.state.borrow_mut().lyrics.keeping = Some((id, handle));
    }

    /// Stops looking up a removed download's lyrics.
    pub(in crate::app) fn drop_download_lyrics(self: &Rc<Self>, id: &str) {
        let keeping = {
            let mut state = self.state.borrow_mut();
            state.lyrics.keeping.take_if(|(kept, _)| kept == id)
        };
        if let Some((_, handle)) = keeping {
            handle.abort();
            self.keep_next_lyrics();
        }
    }

    /// Saves a downloaded song's remote lyrics beside it, once every source was asked.
    fn keep_lyrics<L: Borrow<api::Lyrics>>(
        self: &Rc<Self>,
        id: &str,
        found: &[L],
        whole: bool,
        expected_gen: u64,
    ) {
        let can_keep = {
            let state = self.state.borrow();
            state.downloads.contains(id) && state.lyrics.picks.get(id).record_key().is_none()
        };
        if !whole || found.is_empty() || !can_keep {
            return;
        }
        let lyrics: Vec<&api::Lyrics> = found
            .iter()
            .map(L::borrow)
            .filter(|l| l.source != api::lyrics::FROM_FILE)
            .collect();
        if lyrics.is_empty() {
            return;
        }
        let Ok(json) = serde_json::to_vec(&lyrics) else {
            return;
        };
        let id = id.to_owned();
        let save = self.rt.spawn_blocking({
            let id = id.clone();
            move || {
                let _ = lyrics_cache::if_current(&id, expected_gen, || {
                    downloads::keep_lyrics(&id, &json);
                });
            }
        });
        self.spawn(save, move |app, _| {
            app.state.borrow().downloads.drop_stray_lyrics(&id);
        });
    }

    fn lyrics_fetched(
        self: &Rc<Self>,
        id: String,
        generation: u64,
        cache_gen: u64,
        hub_eligible: bool,
        result: api::Result<FetchedLyrics>,
    ) {
        let stale_pick = {
            let mut state = self.state.borrow_mut();
            let lyrics = &mut state.lyrics;
            if !lyrics.take_matching_fetch(&id, generation) {
                return;
            }
            let pick = lyrics.picks.get(&id);
            let stale = result
                .as_ref()
                .is_ok_and(|f| !pick.matches_record(f.record.as_ref()));
            if stale && lyrics.shown_for.as_deref() == Some(id.as_str()) {
                lyrics.shown_for = None;
            }
            stale
        };
        // fetched for a record no longer picked, so the song shown asks again for the new pick
        if stale_pick {
            self.load_lyrics();
            self.prefetch_sung();
            self.keep_next_lyrics();
            return;
        }
        let (from_cache, keep, result) = match result {
            Ok(fetched) => {
                let keep = should_keep_lyrics(
                    fetched.found.provisional,
                    fetched.record.as_ref(),
                    &fetched.found.lyrics,
                );
                if keep && !fetched.saved_to_download {
                    self.keep_lyrics(&id, &fetched.found.lyrics, fetched.found.whole, cache_gen);
                }
                let lyrics: Found = fetched.found.lyrics.into_iter().map(Rc::new).collect();
                (
                    fetched.from_cache,
                    keep,
                    Ok((lyrics, fetched.found.whole, fetched.record)),
                )
            }
            Err(err) => (true, false, Err(err)),
        };
        let wants_pass = result.as_ref().is_ok_and(|(found, whole, _)| {
            should_check_lyrics_pass(hub_eligible, from_cache, *whole, found, hub::wants_check())
        });
        // Not while it is already showing, as after the hub's pass.
        let loading = self.ui().get_lyrics_loading();
        let (shown, clear_shown_for) = {
            let mut state = self.state.borrow_mut();
            let lyrics = &mut state.lyrics;
            let is_shown = lyrics.shown_for.as_ref() == Some(&id);
            match &result {
                Ok((found, whole, record)) => {
                    let show = is_shown && (loading || *found != lyrics.found);
                    if keep {
                        lyrics.cache.set(
                            id.clone(),
                            Cached {
                                found: found.clone(),
                                whole: *whole,
                                record: record.clone(),
                            },
                        );
                    }
                    // provisional and empty searched-record answers aren't locked in, so reopen retries
                    (show, is_shown && !keep)
                }
                // keep any lyrics already on screen on refetch errors, and retry next time if loading
                Err(e) => {
                    if is_shown && !loading {
                        log::debug!("lyrics looked up again failed: {e}");
                    }
                    let show = is_shown && loading;
                    if show {
                        lyrics.shown_for = None;
                    }
                    (show, false)
                }
            }
        };
        if shown {
            match result {
                Ok((found, ..)) => self.show_found(found),
                Err(e) => self.show_message(&tr!("Couldn't load lyrics: {}", e)),
            }
        }
        if clear_shown_for {
            let mut state = self.state.borrow_mut();
            if state.lyrics.shown_for.as_deref() == Some(&id) {
                state.lyrics.shown_for = None;
            }
        }
        // `prefetch_sung` waited for these, or asks itself after a failure.
        self.prefetch_sung();
        if wants_pass {
            self.check_lyrics_pass();
        }
        // A download waiting on a hold of the hub, which this may outlast.
        self.keep_next_lyrics();
    }

    fn show_found(self: &Rc<Self>, found: Found) {
        match self.keep_found(found) {
            Some(lyrics) => self.show_lyrics(lyrics),
            None => self.show_message(tr!("Lyrics aren't available for this song.")),
        }
    }

    fn show_message(self: &Rc<Self>, message: &str) {
        self.keep_found(Found::new());
        self.show_lyrics(Rc::new(api::Lyrics::plain(message, String::new())));
    }

    /// Keeps the shown song's lyrics for the picker, with its timing, and
    /// returns those picked.
    fn keep_found(&self, found: Found) -> Option<Rc<api::Lyrics>> {
        let (sync, shown) = {
            let mut state = self.state.borrow_mut();
            let (sync, shown) = sync_found(
                state.lyrics.shown_for.as_deref(),
                state.queue.current(),
                &state.lyrics.picks,
                &found,
            );
            state.lyrics.found = found;
            state.lyrics.offset = sync.offset;
            (sync, shown)
        };
        let ui = self.ui();
        let extras = ui.global::<LyricsExtras>();
        extras.set_sources(ModelRc::new(VecModel::from(sync.names)));
        extras.set_source(sync.index);
        extras.set_offset(sync.tenths.into());
        extras.set_can_search(sync.can_search);
        extras.set_has_record(sync.has_record);
        extras.set_picked_source(sync.picked_source);
        shown
    }

    /// Saves and shows a search result picked by hand, if its song still plays.
    pub(in crate::app) fn pick_searched_lyrics(
        self: &Rc<Self>,
        song_id: String,
        result: api::lyrics::search::SearchResult,
    ) {
        let (found, save_lyrics, resume_keep) = {
            let mut guard = self.state.borrow_mut();
            let state = &mut *guard;
            if state
                .queue
                .current()
                .is_none_or(|track| track.id != song_id || !can_search_track(track))
            {
                return;
            }
            let lyrics = &mut state.lyrics;
            let wrong = lyrics.picks.get(&song_id).wrong;
            let pick = Pick {
                source: Some(result.source),
                tenths: 0,
                wrong,
                record: Some(result.record.clone()),
            };
            lyrics.picks.set(&song_id, pick);
            if let Some((_, _, handle)) = lyrics.fetching.remove(&song_id) {
                handle.abort();
            }
            let resume_keep =
                if let Some((_, handle)) = lyrics.keeping.take_if(|(kept, _)| *kept == song_id) {
                    handle.abort();
                    true
                } else {
                    false
                };
            state.sung_spans.remove(&song_id);
            let save_lyrics = vec![result.lyrics];
            let found: Found = save_lyrics.iter().cloned().map(Rc::new).collect();
            lyrics.shown_for = Some(song_id.clone());
            lyrics.cache.set(
                song_id.clone(),
                Cached {
                    found: found.clone(),
                    whole: true,
                    record: Some((result.source, result.record.clone())),
                },
            );
            (found, save_lyrics, resume_keep)
        };
        // reserve a generation synchronously so out-of-order blocking writes cannot clobber newer picks
        let write_gen = lyrics_cache::invalidate(&song_id);
        let disk_id = song_id.clone();
        let disk_source = result.source;
        let disk_record = result.record;
        self.rt.spawn_blocking(move || {
            if lyrics_cache::put_record(
                &disk_id,
                disk_source,
                &disk_record,
                &save_lyrics,
                write_gen,
            ) {
                let _ = lyrics_cache::if_current(&disk_id, write_gen, || {
                    remove_sidecar_lyrics(&disk_id);
                });
            }
        });
        self.persist_soon();
        self.show_found(found);
        self.prefetch_sung();
        self.push_queued_sung(&song_id);
        if resume_keep {
            self.keep_next_lyrics();
        }
    }

    /// Saves the pick just reset and looks `track`'s lyrics up afresh, past any saved.
    fn refetch_after_reset(self: &Rc<Self>, track: Option<Track>) {
        self.persist_soon();
        if let Some(track) = track {
            self.lyric_timer.stop();
            self.cancel_lyric_picking();
            self.ui().set_lyrics_loading(true);
            self.fetch_lyrics_with(track, true);
        }
    }

    /// Shows the shown song's lyrics from `index` among the picker's sources,
    /// or as found for -1, its timing reset, as one site's fits no other.
    pub(in crate::app) fn pick_lyrics_source(self: &Rc<Self>, index: i32) {
        enum Next {
            Show(Found),
            Refetch(Option<Track>),
        }
        let next = {
            let mut guard = self.state.borrow_mut();
            let state = &mut *guard;
            let lyrics = &mut state.lyrics;
            let Some(id) = lyrics
                .shown_for
                .clone()
                .or_else(|| state.queue.current().map(|t| t.id.clone()))
            else {
                return;
            };
            let available = sources(&lyrics.found);
            let had_record_cache = lyrics.cache.peek(&id).is_some_and(|c| c.record.is_some());
            let pick = lyrics.picks.get(&id);
            match plan_source_pick(pick, &available, index, had_record_cache) {
                SourcePickAction::NoOp => return,
                SourcePickAction::ShowCached(next_pick) => {
                    if !lyrics.picks.set(&id, next_pick) {
                        return;
                    }
                    // copied from the lyrics as picked before, so compute again
                    state.sung_spans.remove(&id);
                    Next::Show(lyrics.found.clone())
                }
                SourcePickAction::Refetch(next_pick) => {
                    lyrics.picks.set(&id, next_pick);
                    let track =
                        lyrics.reset_for_refetch(&id, &mut state.sung_spans, state.queue.current());
                    Next::Refetch(track)
                }
            }
        };
        match next {
            Next::Show(found) => {
                self.persist_soon();
                self.show_found(found);
                self.prefetch_sung();
            }
            Next::Refetch(track) => self.refetch_after_reset(track),
        }
    }

    /// Moves the shown song's lyrics `tenths` of a second later, earlier
    /// below zero.
    pub(in crate::app) fn set_lyrics_offset(self: &Rc<Self>, tenths: i32) {
        let max = i32::from(settings::MAX_TENTHS);
        let tenths = tenths.clamp(-max, max) as i8;
        let (id, source, has_record, picked_source) = {
            let mut guard = self.state.borrow_mut();
            let state = &mut *guard;
            let lyrics = &mut state.lyrics;
            let Some(id) = lyrics
                .active_song_id(state.queue.current())
                .map(str::to_owned)
            else {
                return;
            };
            let mut pick = lyrics.picks.get(&id);
            // a pick not found shows other lyrics, so the timing stays with those instead
            if pick
                .source
                .is_some_and(|s| !lyrics.found.iter().any(|l| Source::of(l) == Some(s)))
            {
                pick.source = Source::of(&lyrics.shown);
                pick.record = None;
            }
            pick.tenths = tenths;
            if !lyrics.picks.set(&id, pick.clone()) {
                return;
            }
            lyrics.offset = pick.seconds();
            // A copy moved with the old timing.
            if let Some(kept) = state.sung_spans.get_mut(&id) {
                *kept = sung_detail_as_picked(&lyrics.found, pick.clone());
            }
            let source = source_index(&sources(&lyrics.found), pick.source);
            let has_record = pick.record.is_some();
            let picked_source = picked_source_label(pick.source);
            (id, source, has_record, picked_source)
        };
        // Live offset nudges replan any queued Automix blend straight away.
        self.push_queued_sung(&id);
        let ui = self.ui();
        let extras = ui.global::<LyricsExtras>();
        extras.set_source(source);
        extras.set_has_record(has_record);
        extras.set_picked_source(picked_source);
        extras.set_offset(tenths.into());
        self.persist_soon();
        self.show_lyric_line(f64::from(ui.get_np_position()));
    }

    /// Marks the currently shown source wrong, drops cached/saved lyrics, and refetches others.
    pub(in crate::app) fn report_wrong_lyrics(self: &Rc<Self>) {
        self.cancel_lyric_picking();
        let track = {
            let mut state = self.state.borrow_mut();
            let crate::app::State {
                lyrics,
                sung_spans,
                queue,
                ..
            } = &mut *state;
            if lyrics.found.is_empty() {
                return;
            }
            let Some(id) = lyrics.active_song_id(queue.current()).map(str::to_owned) else {
                return;
            };
            let Some(source) = Source::of(&lyrics.shown) else {
                return;
            };
            if !lyrics.picks.report_wrong(&id, source) {
                return;
            }
            lyrics.reset_for_refetch(&id, sung_spans, queue.current())
        };
        self.refetch_after_reset(track);
    }

    pub(in crate::app) fn set_fill_censored_lyrics(self: &Rc<Self>, on: bool) {
        if self.state.borrow().settings.fill_censored_lyrics == on {
            return;
        }
        self.update_settings(|s| s.fill_censored_lyrics = on);
        self.refresh_censored_lyrics();
    }

    /// Swaps the censored words of the lyrics shown in place, so the line
    /// sung and the translations stay as they are.
    pub(in crate::app) fn refresh_censored_lyrics(self: &Rc<Self>) {
        let swapped = {
            let mut state = self.state.borrow_mut();
            let fill = state.settings.fill_censored_lyrics;
            let panel = &mut state.lyrics;
            let shown = &panel.shown;
            if panel.found.is_empty() || shown.refills.is_empty() || shown.filled == fill {
                return;
            }
            let swapped = Rc::new(shown.filling(fill));
            panel.shown = Rc::clone(&swapped);
            swapped
        };
        let model = self.ui().get_lyrics();
        for &i in swapped.refills.keys() {
            let (Some(mut row), Some(text)) = (model.row_data(i), swapped.lines.get(i)) else {
                continue;
            };
            row.words = word_model(text, line_words(&swapped, i));
            row.text = text.into();
            model.set_row_data(i, row);
        }
    }

    fn show_lyrics(self: &Rc<Self>, lyrics: Rc<api::Lyrics>) {
        // Another song or source's lyrics no longer match a picked run.
        self.cancel_lyric_picking();
        let fill = self.state.borrow().settings.fill_censored_lyrics;
        let lyrics = apply_censored_setting(lyrics, fill);
        let ui = self.ui();
        // Skips the empty ones, as a `SharedString` of "" still allocates.
        let extra = |lines: &[String], i: usize| {
            lines
                .get(i)
                .filter(|text| !text.is_empty())
                .map(Into::into)
                .unwrap_or_default()
        };
        let lines = lyrics.lines.iter().enumerate().map(|(i, text)| {
            let bg = lyrics.background.get(i).map_or("", String::as_str);
            let (interlude_start, interlude_end) = interlude(&lyrics, i).unwrap_or_default();
            LyricLine {
                text: text.into(),
                translation: extra(&lyrics.translations, i),
                romanised: extra(&lyrics.romanised, i),
                words: word_model(text, line_words(&lyrics, i)),
                background: extra(&lyrics.background, i),
                background_words: word_model(bg, lyrics.background_words(i)),
                trailing: lyrics.trailing.binary_search(&i).is_ok(),
                pickable: !is_break(text),
                interlude_start,
                interlude_end,
            }
        });
        ui.set_lyrics(ModelRc::new(VecModel::from_iter(lines)));
        // a message has no backing found lyrics so offers neither extras nor sharing
        let found = !self.state.borrow().lyrics.found.is_empty();
        let extras = ui.global::<LyricsExtras>();
        let lines_rtl = reads_right_to_left(&lyrics.lines);
        extras.set_lines_rtl(lines_rtl);
        extras.set_translation_rtl(if lyrics.translations.is_empty() {
            lines_rtl
        } else {
            translation_reads_right_to_left(&lyrics.lines, &lyrics.translations)
        });
        extras.set_has_translation(!lyrics.translations.is_empty() || found);
        extras.set_has_romanisation(
            !lyrics.romanised.is_empty() || found && romanise::wanted(&lyrics.lines),
        );
        extras.set_can_report_wrong(found && Source::of(&lyrics).is_some());
        extras.set_machine_translated(false);
        ui.global::<LyricShare>()
            .set_available(found && lyrics.lines.iter().any(|line| !is_break(line)));
        ui.set_lyrics_synced(lyrics.is_synced());
        // Kept in English, as sources are told apart and saved by it.
        let source = if lyrics.source == api::lyrics::FROM_FILE {
            tr!("From your file").to_owned()
        } else if Source::of(&lyrics) == Some(Source::Captions) {
            tr!("Source: {}", source_display_name(Source::Captions))
        } else {
            (lyrics.source.strip_prefix("Source: "))
                .map_or_else(|| lyrics.source.clone(), |site| tr!("Source: {}", site))
        };
        ui.set_lyrics_source(source.into());
        ui.set_lyrics_current(-1);
        ui.set_lyrics_loading(false);
        {
            let panel = &mut self.state.borrow_mut().lyrics;
            panel.shown = lyrics;
            panel.made.forget();
            panel.reset_cursor();
        }
        self.make_lyrics_extras();
        // The bar's position, which is the restored one before playing.
        self.show_lyric_line(f64::from(ui.get_np_position()));
    }

    /// Lights up the lyric line being sung at `position` and sets the clock
    /// its words fill by, when synced lyrics are on screen. A line starting
    /// before the next tick is lit by a timer, so it lands on the beat.
    pub(in crate::app) fn show_lyric_line(self: &Rc<Self>, position: f64) {
        let ui = self.ui();
        if !self.lyrics_visible(&ui) {
            return;
        }
        let speed = self.effective_speed();
        let playing = self.is_playing_now();
        let rate = if playing { speed as f32 } else { 0.0 };
        let now = Instant::now();
        let (line, line_changed, next_start, push_clock, position) = {
            let mut state = self.state.borrow_mut();
            let offset = state.settings.lyrics_offset;
            let panel = &mut state.lyrics;
            if !panel.shown.is_synced() {
                return;
            }
            let position = panel.time(position, offset);
            let lyrics = &panel.shown;
            let line_idx = find_lyric_line(&lyrics.starts, position, panel.last_line);
            let line = line_idx as i32 - 1;
            let line_changed = line != panel.last_line;
            if line_changed {
                panel.last_line = line;
                let words = line_idx.checked_sub(1).map(|i| {
                    let own = lyrics.words.get(i).map_or(&[][..], Vec::as_slice);
                    own.iter().chain(lyrics.background_words(i))
                });
                // A long break runs the same clock, its dots filling by it.
                let break_end = || interlude(lyrics, line_idx.checked_sub(1)?).map(|span| span.1);
                panel.last_line_until = words
                    .and_then(|words| words.map(|w| w.end).reduce(f32::max))
                    .or_else(break_end);
            }
            let push_clock = match panel.last_line_until {
                Some(until) => {
                    if should_push_clock(panel.last_clock, line_changed, now, position, rate, until)
                    {
                        panel.last_clock = Some((now, position, rate, until));
                        Some(until)
                    } else {
                        None
                    }
                }
                None => {
                    panel.last_clock = None;
                    None
                }
            };
            (
                line,
                line_changed,
                lyrics.starts.get(line_idx).copied(),
                push_clock,
                position,
            )
        };
        if line_changed {
            ui.set_lyrics_current(line);
        }
        if let Some(until) = push_clock {
            let clock = ui.global::<LyricsClock>();
            clock.set_until(until);
            clock.set_at(position as f32);
            clock.set_rate(rate);
        }
        if let Some(wait) = lyric_timer_wait(next_start, position, speed, playing) {
            self.after(&self.lyric_timer, wait, |app| {
                app.show_lyric_line(app.position())
            });
        } else if self.lyric_timer.running() {
            self.lyric_timer.stop();
        }
    }

    /// Runs Cloudflare's check for the hub's pass when it's due, while the
    /// window is on screen, as it passes only there.
    pub(in crate::app) fn check_lyrics_pass(self: &Rc<Self>) {
        let ui = self.ui();
        // stay out of the way while a sign-in window is open
        let signing_in = || {
            self.sign_in_window.borrow().is_some()
                || ui.get_signing_in_browser()
                || ui.get_spotify_signing_in()
        };
        if let Some(pass) = self.lyrics_pass.borrow_mut().as_mut() {
            if let PassCheck::Verifying { recheck } = pass {
                *recheck = true;
            }
            return;
        }
        if signing_in() || !window::is_shown(&ui) || !hub::wants_check() {
            hub::check_skipped();
            return;
        }
        hub::begin_renewal();
        // hold while WebView2 starts since message pumping can re-enter here
        *self.lyrics_pass.borrow_mut() = Some(PassCheck::Starting);
        let weak = Rc::downgrade(self);
        let done = move |token| {
            if let Some(app) = weak.upgrade() {
                app.lyrics_pass_checked(token);
            }
        };
        let started = lyrics_pass::Check::start(&ui, done);
        let (pass, skipped) = match started {
            Ok(check) if !signing_in() && window::is_shown(&ui) => {
                (Some(PassCheck::Running { _check: check }), false)
            }
            // sign-in opened or the window hid meanwhile, so drop the check and wake waiters
            Ok(_) => (None, true),
            Err(e) => {
                log::warn!("could not run the lyrics check: {e}");
                hub::check_failed();
                (None, false)
            }
        };
        *self.lyrics_pass.borrow_mut() = pass;
        if skipped {
            hub::check_skipped();
        }
    }

    fn lyrics_pass_checked(self: &Rc<Self>, token: Option<String>) {
        // The first answer ends the check; any after it are dropped.
        let Some(check) = self.take_running_lyrics_pass() else {
            return;
        };
        // Held while its WebView2 closes, so no check starts meanwhile.
        *self.lyrics_pass.borrow_mut() = Some(PassCheck::Verifying { recheck: false });
        drop(check);
        let Some(token) = token else {
            log::info!("the lyrics check didn't pass");
            hub::check_failed();
            let recheck = matches!(
                self.lyrics_pass.borrow_mut().take(),
                Some(PassCheck::Verifying { recheck: true })
            );
            if recheck {
                self.check_lyrics_pass();
            }
            return;
        };
        self.spawn(hub::verify(token), |app, verified| {
            let recheck = matches!(
                app.lyrics_pass.borrow_mut().take(),
                Some(PassCheck::Verifying { recheck: true })
            );
            match verified {
                Some(true) => {
                    if recheck {
                        app.check_lyrics_pass();
                    }
                    if hub::has_pass() {
                        app.refetch_lyrics();
                        app.keep_next_lyrics();
                    }
                }
                Some(false) => {
                    if recheck {
                        app.check_lyrics_pass();
                    }
                }
                None => {
                    log::info!("the lyrics hub gave no pass");
                    hub::check_failed();
                    if recheck {
                        app.check_lyrics_pass();
                    }
                }
            }
        });
    }

    /// Asks again, now the hub can be asked, for the song shown if its lyrics
    /// were found without it; they stay until the new ones arrive.
    fn refetch_lyrics(self: &Rc<Self>) {
        let ui = self.ui();
        let visible = self.lyrics_visible(&ui);
        let loading = ui.get_lyrics_loading();
        let track = {
            let mut guard = self.state.borrow_mut();
            let state = &mut *guard;
            state.lyrics.plan_pass_refetch(
                state.queue.current(),
                visible,
                loading,
                hub::missed_since,
            )
        };
        if let Some(track) = track {
            self.fetch_lyrics(track);
        }
    }

    fn take_running_lyrics_pass(&self) -> Option<PassCheck> {
        self.lyrics_pass
            .borrow_mut()
            .take_if(|pass| matches!(pass, PassCheck::Running { .. }))
    }

    /// Takes out a running check, as sign-in's WebView2 would share its folder;
    /// it closes as the caller drops it, and fetches waiting on it go on.
    pub(in crate::app) fn stop_lyrics_pass(&self) -> Option<PassCheck> {
        let check = self.take_running_lyrics_pass();
        if check.is_some() {
            hub::check_skipped();
        }
        check
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn most_lettered_lines_decide_right_to_left() {
        assert!(reads_right_to_left(["שלום עולם", "אהבה", "Hey"]));
        assert!(reads_right_to_left(["مرحبا", "حبيبي", "ok", "يا"]));
        assert!(!reads_right_to_left([
            "שלום",
            "مرحبا",
            "one",
            "two",
            "three"
        ]));
        // Lines without a letter don't vote, and a tie stays left to right.
        assert!(reads_right_to_left(["♪", "", "2024", "שלום"]));
        assert!(!reads_right_to_left(["שלום", "one"]));
        assert!(!reads_right_to_left(["♪", "123"]));
        assert!(!reads_right_to_left::<&str>([]));
        // Translation-only shows a line where its translation is missing.
        let lines = ["שלום".to_owned(), "אהבה".to_owned(), "♪".to_owned()];
        let translations = ["Hello".to_owned(), String::new(), String::new()];
        assert!(!translation_reads_right_to_left(&lines, &translations[..1]));
        assert!(translation_reads_right_to_left(&lines, &[]));
        assert!(!translation_reads_right_to_left(&lines, &translations));
        let english = ["Hello".to_owned(), "Love".to_owned()];
        assert!(!translation_reads_right_to_left(&lines, &english));
    }

    #[test]
    fn long_synced_breaks_get_dots() {
        let lyrics = api::Lyrics {
            lines: ["", "One", "♪", "Two", "", "Three", ""]
                .map(String::from)
                .into(),
            starts: vec![0.0, 6.0, 8.0, 13.0, 15.0, 18.0, 20.0],
            ..api::Lyrics::default()
        };
        assert_eq!(interlude(&lyrics, 0), Some((0.0, 6.0)), "first line");
        assert_eq!(interlude(&lyrics, 1), None, "sung");
        assert_eq!(interlude(&lyrics, 2), Some((8.0, 13.0)), "♪ for 5 s");
        assert_eq!(interlude(&lyrics, 4), None, "3 s is a pause");
        // the last runs to its end, which caps at the line's longest
        assert_eq!(interlude(&lyrics, 6), Some((20.0, 25.0)), "last line");
        assert_eq!(interlude(&lyrics, 7), None);
        let ended = api::Lyrics {
            ends: vec![1.0, 7.0, 9.0, 14.0, 16.0, 19.0, 23.0],
            ..lyrics.clone()
        };
        assert_eq!(interlude(&ended, 6), None, "last line ending in 3 s");
        let backed = api::Lyrics {
            background: ["", "", "ooh", "", "", "", ""].map(String::from).into(),
            ..lyrics.clone()
        };
        assert_eq!(interlude(&backed, 2), None, "background sung over it");
        assert_eq!(interlude(&backed, 0), Some((0.0, 6.0)));
        let plain = api::Lyrics::plain("One\n\nTwo", String::new());
        assert_eq!(interlude(&plain, 1), None, "unsynced");
    }

    #[test]
    fn sung_spans_move_with_the_timing_set_for_the_lyrics_shown() {
        let timed = |start: f64, source: &str| api::Lyrics {
            lines: vec!["Alpha".into()],
            starts: vec![start],
            ends: vec![start + 2.0],
            source: source.into(),
            ..api::Lyrics::default()
        };
        let found = [timed(10.0, ""), timed(20.0, "Source: KuGou")];
        let pick = |source, tenths| Pick {
            source,
            tenths,
            wrong: Default::default(),
            record: None,
        };
        assert_eq!(
            sung_detail_as_picked(&found, pick(None, 15)),
            Some(FoundSung {
                spans: vec![11.5..13.5],
                guess: false,
                exact_ends: None,
            })
        );
        assert_eq!(
            sung_detail_as_picked(&found, pick(Some(Source::KuGou), -5)),
            Some(FoundSung {
                spans: vec![19.5..21.5],
                guess: false,
                exact_ends: None,
            })
        );
        assert_eq!(
            sung_detail_as_picked(&found, pick(Some(Source::SpicyLyrics), 15)),
            Some(FoundSung {
                spans: vec![10.0..12.0],
                guess: false,
                exact_ends: None,
            }),
            "set for a source not found"
        );
        let mut wrong_pick = pick(None, 15);
        wrong_pick.wrong.insert(Source::YouTube);
        assert_eq!(
            sung_detail_as_picked(&found, wrong_pick),
            Some(FoundSung {
                spans: vec![21.5..23.5],
                guess: false,
                exact_ends: None,
            }),
            "automatic skips sources reported wrong"
        );
        assert_eq!(
            sung_detail_as_picked::<api::Lyrics>(&[], pick(None, 15)),
            None
        );

        // Word-synced lyrics carry exact_ends flags through FoundSung.
        let word_timed = api::Lyrics {
            lines: vec!["Alpha".into()],
            starts: vec![10.0],
            ends: vec![11.0],
            words: vec![vec![api::lyrics::Word {
                byte_start: 0,
                byte_end: 5,
                start: 10.0,
                end: 11.0,
            }]],
            source: "Source: lrc.red".into(),
            ..api::Lyrics::default()
        };
        assert_eq!(
            sung_detail_as_picked(&[word_timed], pick(None, 5)),
            Some(FoundSung {
                spans: vec![10.5..11.5],
                guess: false,
                exact_ends: Some(vec![true]),
            })
        );
    }

    #[test]
    fn merges_embedded_file_lyrics_with_synced_beating_plain() {
        let plain_remote = api::Lyrics::plain("Remote plain", "Source: YouTube".into());
        let synced_remote = api::Lyrics {
            lines: vec!["Remote synced".into()],
            starts: vec![1.0],
            source: "Source: LRCLIB".into(),
            ..Default::default()
        };
        let plain_file = api::Lyrics::plain("File plain", api::lyrics::FROM_FILE.into());
        let synced_file = api::Lyrics {
            lines: vec!["File synced".into()],
            starts: vec![1.0],
            source: api::lyrics::FROM_FILE.into(),
            ..Default::default()
        };

        // Synced embedded file lyrics beat plain remote lyrics.
        let merged = merge_embedded_lyrics(vec![plain_remote.clone()], Some(synced_file.clone()));
        assert_eq!(merged[0].source, api::lyrics::FROM_FILE);
        assert_eq!(merged.len(), 2);

        // Synced remote lyrics stay first ahead of plain embedded lyrics.
        let merged = merge_embedded_lyrics(vec![synced_remote.clone()], Some(plain_file.clone()));
        assert_eq!(merged[0].source, "Source: LRCLIB");
        assert_eq!(merged[1].source, api::lyrics::FROM_FILE);

        // Existing FROM_FILE entry is deduplicated cleanly.
        let merged = merge_embedded_lyrics(vec![plain_file, plain_remote], Some(synced_file));
        assert_eq!(
            merged
                .iter()
                .filter(|l| l.source == api::lyrics::FROM_FILE)
                .count(),
            1
        );
    }

    #[test]
    fn translation_mode_cycles_and_wrong_report_skips_reported_sources() {
        use settings::LyricsTranslation;

        assert_eq!(LyricsTranslation::Off.next(), LyricsTranslation::Under);
        assert_eq!(LyricsTranslation::Under.next(), LyricsTranslation::Only);
        assert_eq!(LyricsTranslation::Only.next(), LyricsTranslation::Off);
        assert!(!LyricsTranslation::Off.is_on());
        assert!(LyricsTranslation::Under.is_on());
        assert!(LyricsTranslation::Only.is_on());

        // Reporting wrong records the source and excludes it from automatic selection.
        let mut picks = settings::LyricsPicks::default();
        let found = vec![
            api::Lyrics::plain("YouTube", "Source: YouTube".into()),
            api::Lyrics::plain("KuGou", "Source: KuGou".into()),
            api::Lyrics::plain("File", api::lyrics::FROM_FILE.into()),
        ];
        assert!(picks.report_wrong("song1", Source::YouTube));
        let pick = picks.get("song1");
        let chosen = picked(&found, pick.source, &pick.wrong).unwrap();
        assert_eq!(chosen.source, "Source: KuGou");

        assert!(picks.report_wrong("song1", Source::KuGou));
        let pick = picks.get("song1");
        let chosen = picked(&found, pick.source, &pick.wrong).unwrap();
        assert_eq!(chosen.source, api::lyrics::FROM_FILE);
    }

    #[test]
    fn memory_cache_evicts_least_recently_used_past_cache_limit() {
        let mut lyrics = Lyrics::default();
        for i in 0..CACHE_LIMIT {
            lyrics.cache.set(
                format!("song-{i}"),
                Cached {
                    found: Vec::new(),
                    whole: true,
                    record: None,
                },
            );
        }
        // Touching song-0 promotes it ahead of song-1.
        assert!(lyrics.cache.get("song-0").is_some());
        lyrics.cache.set(
            "song-new".into(),
            Cached {
                found: Vec::new(),
                whole: true,
                record: None,
            },
        );
        assert!(lyrics.has_cached("song-0"));
        assert!(!lyrics.has_cached("song-1"), "oldest untouched entry went");
        assert!(lyrics.has_cached("song-new"));
        assert_eq!(lyrics.cache.len(), CACHE_LIMIT);
    }

    #[test]
    fn gates_lyrics_pass_check_to_live_fetches_without_word_timing() {
        let plain = [Rc::new(api::Lyrics::plain(
            "Hello",
            "Source: YouTube".into(),
        ))];
        let word_synced = [Rc::new(api::Lyrics {
            lines: vec!["Hello".into()],
            starts: vec![1.0],
            words: vec![vec![api::lyrics::Word {
                byte_start: 0,
                byte_end: 5,
                start: 1.0,
                end: 2.0,
            }]],
            source: "Source: lrc.red".into(),
            ..Default::default()
        })];
        assert!(should_check_lyrics_pass(true, false, false, &plain, false));
        assert!(!should_check_lyrics_pass(true, true, true, &plain, false));
        assert!(should_check_lyrics_pass(true, true, false, &plain, false));
        assert!(!should_check_lyrics_pass(
            true,
            true,
            false,
            &word_synced,
            false
        ));
        assert!(!should_check_lyrics_pass(false, false, false, &plain, true));
        assert!(!should_check_lyrics_pass(
            true,
            false,
            true,
            &word_synced,
            false
        ));
        assert!(should_check_lyrics_pass(
            true,
            false,
            true,
            &word_synced,
            true
        ));
        assert!(!should_check_lyrics_pass(
            true,
            true,
            true,
            &word_synced,
            true
        ));
    }

    #[test]
    fn can_search_track_enforces_privacy_boundary() {
        let song = Track {
            id: "dQw4w9WgXcQ".into(),
            ..Track::default()
        };
        assert!(can_search_track(&song));

        let video = Track {
            video: true,
            ..song.clone()
        };
        assert!(can_search_track(&video));

        let local = Track {
            id: r"C:\Music\track.flac".into(),
            ..Track::default()
        };
        assert!(!can_search_track(&local));

        let bad_id = Track {
            id: "short".into(),
            ..Track::default()
        };
        assert!(!can_search_track(&bad_id));

        let upload = Track {
            upload: true,
            ..song.clone()
        };
        assert!(!can_search_track(&upload));

        let episode = Track {
            episode: Some(Box::default()),
            ..song
        };
        assert!(!can_search_track(&episode));
    }

    #[test]
    fn censored_setting_swaps_refills_in_place_without_refetching() {
        let original_line = "Look what the f**k you did";
        let donor = api::Lyrics {
            lines: vec![
                "Look what the fuck you did".into(),
                "Never gonna stop it now".into(),
                "Running through the night again".into(),
                "Holding on until the end".into(),
            ],
            ..api::Lyrics::default()
        };
        let censored = api::Lyrics {
            lines: vec![
                original_line.into(),
                "Never gonna stop it now".into(),
                "Running through the night again".into(),
                "Holding on until the end".into(),
            ],
            starts: vec![1.0, 4.0, 7.0, 10.0],
            words: vec![
                vec![
                    api::lyrics::Word {
                        byte_start: 0,
                        byte_end: 14,
                        start: 1.0,
                        end: 1.8,
                    },
                    api::lyrics::Word {
                        byte_start: 14,
                        byte_end: 18,
                        start: 1.8,
                        end: 2.2,
                    },
                    api::lyrics::Word {
                        byte_start: 18,
                        byte_end: 26,
                        start: 2.2,
                        end: 3.0,
                    },
                ],
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ],
            source: "Source: Better Lyrics".into(),
            ..api::Lyrics::default()
        };
        let filled = Rc::new(censored.uncensored(&[donor]));
        assert!(filled.filled);
        assert_eq!(filled.lines[0], "Look what the fuck you did");

        // matching the current filled state reuses the exact Rc with zero cloning
        let same = apply_censored_setting(Rc::clone(&filled), true);
        assert!(Rc::ptr_eq(&same, &filled));

        // turning the setting off swaps back to the censored text and keeps word timing
        let off = apply_censored_setting(Rc::clone(&filled), false);
        assert!(!off.filled);
        assert_eq!(off.lines[0], original_line);
        assert_eq!(off.words[0], censored.words[0]);

        // turning it back on restores the uncensored line from refills with zero refetch
        let back_on = apply_censored_setting(Rc::clone(&off), true);
        assert!(back_on.filled);
        assert_eq!(*back_on, *filled);

        // lyrics without refills are never cloned regardless of the setting
        let plain = Rc::new(api::Lyrics::plain("Clean line", "Source: YouTube".into()));
        assert!(Rc::ptr_eq(
            &apply_censored_setting(Rc::clone(&plain), false),
            &plain
        ));
        assert!(Rc::ptr_eq(
            &apply_censored_setting(Rc::clone(&plain), true),
            &plain
        ));
    }

    #[test]
    fn source_pick_preserves_searched_record_and_resets_to_automatic() {
        let wrong = HashSet::from([Source::YouTube]);
        let searched = Pick {
            source: Some(Source::Lrclib),
            tenths: 4,
            wrong: wrong.clone(),
            record: Some("42".into()),
        };

        // tapping the active source pill leaves the searched record and timing untouched
        assert_eq!(
            plan_source_pick(searched.clone(), &[Source::Lrclib], 0, true),
            SourcePickAction::NoOp
        );

        // returning to automatic clears the record and triggers a normal refetch
        assert_eq!(
            plan_source_pick(searched.clone(), &[Source::Lrclib], -1, true),
            SourcePickAction::Refetch(Pick {
                source: None,
                tenths: 0,
                wrong: wrong.clone(),
                record: None,
            })
        );

        // even when the searched record failed to load, automatic still resets and refetches
        assert_eq!(
            plan_source_pick(searched.clone(), &[], -1, false),
            SourcePickAction::Refetch(Pick {
                source: None,
                tenths: 0,
                wrong: wrong.clone(),
                record: None,
            })
        );

        // switching from a searched record to another site clears the record and refetches
        assert_eq!(
            plan_source_pick(searched, &[Source::KuGou, Source::Lrclib], 0, true),
            SourcePickAction::Refetch(Pick {
                source: Some(Source::KuGou),
                tenths: 0,
                wrong: wrong.clone(),
                record: None,
            })
        );

        // normal source switches swap locally without refetching and ignore re-taps
        let normal = Pick {
            source: Some(Source::KuGou),
            tenths: -3,
            wrong: wrong.clone(),
            record: None,
        };
        assert_eq!(
            plan_source_pick(normal.clone(), &[Source::KuGou, Source::Lrclib], 0, false),
            SourcePickAction::NoOp
        );
        assert_eq!(
            plan_source_pick(normal.clone(), &[Source::KuGou, Source::Lrclib], 1, false),
            SourcePickAction::ShowCached(Pick {
                source: Some(Source::Lrclib),
                tenths: 0,
                wrong: wrong.clone(),
                record: None,
            })
        );
        assert_eq!(
            plan_source_pick(normal, &[Source::KuGou, Source::Lrclib], -1, false),
            SourcePickAction::ShowCached(Pick {
                source: None,
                tenths: 0,
                wrong,
                record: None,
            })
        );
        assert_eq!(
            plan_source_pick(Pick::default(), &[Source::KuGou], -1, false),
            SourcePickAction::NoOp
        );
        assert_eq!(
            plan_source_pick(Pick::default(), &[Source::KuGou], 5, false),
            SourcePickAction::NoOp
        );
    }

    #[test]
    fn ram_cache_matches_record_keys_and_guards_provisional_or_empty_record() {
        let mut lyrics = Lyrics::default();
        let timed = Rc::new(api::Lyrics {
            lines: vec!["Alpha".into()],
            starts: vec![10.0],
            ends: vec![12.0],
            source: "Source: LRCLIB".into(),
            ..api::Lyrics::default()
        });
        lyrics.cache.set(
            "dQw4w9WgXcQ".into(),
            Cached {
                found: vec![Rc::clone(&timed)],
                whole: true,
                record: Some((Source::Lrclib, "42".into())),
            },
        );
        // default pick has no record so the record-tagged cache entry does not match
        assert!(!lyrics.has_cached("dQw4w9WgXcQ"));
        assert_eq!(lyrics.sung_detail("dQw4w9WgXcQ"), None);

        lyrics.picks.set(
            "dQw4w9WgXcQ",
            Pick {
                source: Some(Source::Lrclib),
                tenths: 5,
                wrong: HashSet::new(),
                record: Some("42".into()),
            },
        );
        assert!(lyrics.has_cached("dQw4w9WgXcQ"));
        assert_eq!(
            lyrics.sung_detail("dQw4w9WgXcQ"),
            Some(Some(FoundSung {
                spans: vec![10.5..12.5],
                guess: false,
                exact_ends: None,
            }))
        );

        // switching to a different record id invalidates the RAM match
        lyrics.picks.set(
            "dQw4w9WgXcQ",
            Pick {
                source: Some(Source::Lrclib),
                tenths: 0,
                wrong: HashSet::new(),
                record: Some("99".into()),
            },
        );
        assert!(!lyrics.has_cached("dQw4w9WgXcQ"));

        let record = (Source::Lrclib, "42".to_owned());
        let timed_slice = std::slice::from_ref(timed.as_ref());
        assert!(!should_keep_lyrics(true, None, timed_slice));
        assert!(should_keep_lyrics(false, None, &[]));
        assert!(!should_keep_lyrics(false, Some(&record), &[]));
        assert!(should_keep_lyrics(false, Some(&record), timed_slice));
    }

    #[test]
    fn sync_found_populates_search_record_and_picked_source_state() {
        let song = Track {
            id: "dQw4w9WgXcQ".into(),
            ..Track::default()
        };
        let lrclib = Rc::new(api::Lyrics::plain("Line", "Source: LRCLIB".into()));
        let kugou = Rc::new(api::Lyrics::plain("Line", "Source: KuGou".into()));
        let mut picks = settings::LyricsPicks::default();

        // default pick on a public song enables search with empty picked source
        let (sync, shown) = sync_found(
            Some(&song.id),
            Some(&song),
            &picks,
            &[Rc::clone(&kugou), Rc::clone(&lrclib)],
        );
        assert_eq!(
            sync.names,
            vec![SharedString::from("KuGou"), SharedString::from("LRCLIB")]
        );
        assert_eq!(sync.index, -1);
        assert_eq!(sync.tenths, 0);
        assert_eq!(sync.offset, 0.0);
        assert!(sync.can_search);
        assert!(!sync.has_record);
        assert_eq!(sync.picked_source, "");
        assert_eq!(shown, Some(Rc::clone(&kugou)));

        // hand-picked search record surfaces its source name and active record flag
        picks.set(
            &song.id,
            Pick {
                source: Some(Source::Lrclib),
                tenths: 4,
                wrong: HashSet::new(),
                record: Some("42".into()),
            },
        );
        let (sync, shown) = sync_found(
            Some(&song.id),
            Some(&song),
            &picks,
            std::slice::from_ref(&lrclib),
        );
        assert_eq!(sync.names, vec![SharedString::from("LRCLIB")]);
        assert_eq!(sync.index, 0);
        assert_eq!(sync.tenths, 4);
        assert_eq!(sync.offset, 0.4);
        assert!(sync.can_search);
        assert!(sync.has_record);
        assert_eq!(sync.picked_source, "LRCLIB");
        assert_eq!(shown, Some(Rc::clone(&lrclib)));

        // unavailable lyrics keep can_search, has_record, and picked_source intact
        let (sync, shown) = sync_found(Some(&song.id), Some(&song), &picks, &[]);
        assert!(sync.names.is_empty());
        assert_eq!(sync.index, -1);
        assert!(sync.can_search);
        assert!(sync.has_record);
        assert_eq!(sync.picked_source, "LRCLIB");
        assert_eq!(shown, None);

        // missing picked source zeroes offset while keeping the picked source label
        picks.set(
            &song.id,
            Pick {
                source: Some(Source::NetEase),
                tenths: 6,
                wrong: HashSet::new(),
                record: None,
            },
        );
        let (sync, shown) = sync_found(
            Some(&song.id),
            Some(&song),
            &picks,
            std::slice::from_ref(&kugou),
        );
        assert_eq!(sync.index, -1);
        assert_eq!(sync.tenths, 0);
        assert_eq!(sync.offset, 0.0);
        assert!(sync.can_search);
        assert!(!sync.has_record);
        assert_eq!(sync.picked_source, "NetEase Cloud Music");
        assert_eq!(shown, Some(Rc::clone(&kugou)));

        // provisional lyrics whose shown_for cleared still resolve against the current song
        picks.set(
            &song.id,
            Pick {
                source: Some(Source::Captions),
                tenths: 0,
                wrong: HashSet::new(),
                record: None,
            },
        );
        let captions = Rc::new(api::Lyrics::plain(
            "Line",
            "Source: YouTube captions".into(),
        ));
        let (sync, shown) = sync_found(
            None,
            Some(&song),
            &picks,
            &[Rc::clone(&kugou), Rc::clone(&captions)],
        );
        assert!(sync.can_search);
        assert!(!sync.has_record);
        assert_eq!(sync.picked_source, "YouTube captions");
        assert_eq!(sync.index, 1);
        assert_eq!(shown, Some(captions));

        // error or idle messages (no shown_for and no found lyrics) clear every pill flag
        let (sync, shown) = sync_found(None, Some(&song), &picks, &[]);
        assert!(!sync.can_search);
        assert!(!sync.has_record);
        assert_eq!(sync.picked_source, "");
        assert_eq!(shown, None);

        // mismatched shown_for never enables search for another playing song
        let (sync, _) = sync_found(Some("other123456"), Some(&song), &picks, &[]);
        assert!(!sync.can_search);

        // local files, private uploads, and episodes never allow manual search
        let local = Track {
            id: r"C:\Music\track.flac".into(),
            ..Track::default()
        };
        let (sync, _) = sync_found(Some(&local.id), Some(&local), &picks, &[]);
        assert!(!sync.can_search);
        assert!(!sync.has_record);
        assert_eq!(sync.picked_source, "");

        let upload = Track {
            upload: true,
            ..song.clone()
        };
        let (sync, _) = sync_found(
            Some(&upload.id),
            Some(&upload),
            &picks,
            std::slice::from_ref(&kugou),
        );
        assert!(!sync.can_search);

        let episode = Track {
            episode: Some(Box::default()),
            ..song
        };
        let (sync, _) = sync_found(Some(&episode.id), Some(&episode), &picks, &[]);
        assert!(!sync.can_search);
    }

    #[tokio::test]
    async fn take_matching_fetch_rejects_removed_or_mismatched_generations() {
        let mut lyrics = Lyrics::default();
        let handle = tokio::spawn(std::future::pending::<()>()).abort_handle();
        lyrics
            .fetching
            .insert("song1".into(), (7, Instant::now(), handle));

        // wrong generation leaves the active entry untouched
        assert!(!lyrics.take_matching_fetch("song1", 6));
        assert!(lyrics.is_fetching("song1"));

        // matching generation removes and accepts the callback once
        assert!(lyrics.take_matching_fetch("song1", 7));
        assert!(!lyrics.is_fetching("song1"));

        // cancelled or already-removed entry is always rejected
        assert!(!lyrics.take_matching_fetch("song1", 7));
        assert!(!lyrics.take_matching_fetch("missing", 1));
    }

    #[tokio::test]
    async fn pass_refetch_preserves_whole_cache_and_in_flight_fetches_that_did_not_miss() {
        let song = Track {
            id: "dQw4w9WgXcQ".into(),
            ..Track::default()
        };
        let whole_entry = Cached {
            found: vec![Rc::new(api::Lyrics::plain(
                "Line",
                "Source: YouTube".into(),
            ))],
            whole: true,
            record: None,
        };
        let partial_entry = Cached {
            found: whole_entry.found.clone(),
            whole: false,
            record: None,
        };

        // in-flight fetch that caught the new pass is neither aborted nor restarted
        let mut lyrics = Lyrics::default();
        lyrics.cache.set("other123456".into(), whole_entry.clone());
        lyrics
            .cache
            .set("partial1234".into(), partial_entry.clone());
        lyrics.shown_for = Some(song.id.clone());
        let handle = tokio::spawn(std::future::pending::<()>()).abort_handle();
        lyrics
            .fetching
            .insert(song.id.clone(), (1, Instant::now(), handle));
        assert_eq!(
            lyrics.plan_pass_refetch(Some(&song), true, true, |_| false),
            None
        );
        assert!(lyrics.is_fetching(&song.id));
        assert!(lyrics.has_cached("other123456"));
        assert!(!lyrics.has_cached("partial1234"));

        // in-flight fetch that timed out waiting on the pass gets aborted and restarted
        assert_eq!(
            lyrics
                .plan_pass_refetch(Some(&song), true, true, |_| true)
                .map(|t| t.id),
            Some(song.id.clone())
        );
        assert!(!lyrics.is_fetching(&song.id));

        // already-whole visible song needs no refetch when the pass callback runs
        let mut whole_lyrics = Lyrics {
            shown_for: Some(song.id.clone()),
            ..Lyrics::default()
        };
        whole_lyrics.cache.set(song.id.clone(), whole_entry.clone());
        assert_eq!(
            whole_lyrics.plan_pass_refetch(Some(&song), true, false, |_| true),
            None
        );
        assert!(whole_lyrics.has_cached(&song.id));

        // provisional song (shown_for cleared) or partial cache entry refetches when visible
        let mut provisional = Lyrics::default();
        assert_eq!(
            provisional
                .plan_pass_refetch(Some(&song), true, false, |_| false)
                .map(|t| t.id),
            Some(song.id.clone())
        );
        assert_eq!(provisional.shown_for.as_deref(), Some(song.id.as_str()));

        let mut partial = Lyrics {
            shown_for: Some(song.id.clone()),
            ..Lyrics::default()
        };
        partial.cache.set(song.id.clone(), partial_entry);
        assert_eq!(
            partial
                .plan_pass_refetch(Some(&song), true, false, |_| false)
                .map(|t| t.id),
            Some(song.id.clone())
        );
        assert!(!partial.has_cached(&song.id));
    }

    #[test]
    fn lyric_timer_wait_scales_by_speed_and_gates_on_active_playback() {
        // stopped, paused, or buffering playback never arms the beat timer
        assert_eq!(lyric_timer_wait(Some(10.125), 10.0, 1.0, false), None);
        assert_eq!(lyric_timer_wait(None, 10.0, 1.0, true), None);
        assert_eq!(lyric_timer_wait(Some(10.0), 10.0, 1.0, true), None);
        assert_eq!(lyric_timer_wait(Some(10.125), 10.0, 0.0, true), None);
        assert_eq!(lyric_timer_wait(Some(10.125), 10.0, f64::NAN, true), None);

        // Cast 1x and faster local speeds scale wall-clock wait inside one 250 ms tick window
        assert_eq!(
            lyric_timer_wait(Some(10.125), 10.0, 1.0, true),
            Some(Duration::from_millis(125))
        );
        assert_eq!(
            lyric_timer_wait(Some(10.25), 10.0, 2.0, true),
            Some(Duration::from_millis(125))
        );
        assert_eq!(lyric_timer_wait(Some(10.375), 10.0, 1.0, true), None);
        assert_eq!(
            lyric_timer_wait(Some(10.375), 10.0, 2.0, true),
            Some(Duration::from_micros(187_500))
        );

        // tiny positive waits clamp to MIN_LYRIC_WAIT so clock jitter cannot busy-spin
        assert_eq!(
            lyric_timer_wait(Some(10.002), 10.0, 1.0, true),
            Some(MIN_LYRIC_WAIT)
        );
    }

    #[tokio::test]
    async fn restore_picks_aborts_live_fetches_and_preserves_download_queue() {
        let mut lyrics = Lyrics {
            fetch_gen: 9,
            ..Lyrics::default()
        };
        lyrics.picks.set(
            "old12345678",
            Pick {
                source: Some(Source::KuGou),
                tenths: 3,
                wrong: HashSet::new(),
                record: None,
            },
        );
        lyrics.cache.set(
            "cached12345".into(),
            Cached {
                found: vec![Rc::new(api::Lyrics::plain(
                    "Line",
                    "Source: YouTube".into(),
                ))],
                whole: true,
                record: None,
            },
        );
        let fetch1 = tokio::spawn(std::future::pending::<()>());
        let fetch2 = tokio::spawn(std::future::pending::<()>());
        lyrics
            .fetching
            .insert("song1".into(), (8, Instant::now(), fetch1.abort_handle()));
        lyrics
            .fetching
            .insert("song2".into(), (9, Instant::now(), fetch2.abort_handle()));
        lyrics.keep_queue.push_back(Track {
            id: "queued12345".into(),
            ..Track::default()
        });
        let keep_task = tokio::spawn(std::future::pending::<()>());
        lyrics.keeping = Some(("keep1234567".into(), keep_task.abort_handle()));

        let mut restored = settings::LyricsPicks::default();
        restored.set(
            "new12345678",
            Pick {
                source: Some(Source::Lrclib),
                tenths: -2,
                wrong: HashSet::new(),
                record: Some("77".into()),
            },
        );
        lyrics.restore_picks(restored);
        tokio::task::yield_now().await;

        assert!(lyrics.fetching.is_empty());
        assert!(fetch1.await.unwrap_err().is_cancelled());
        assert!(fetch2.await.unwrap_err().is_cancelled());
        assert!(lyrics.cache.is_empty());
        assert_eq!(lyrics.picks.get("old12345678"), Pick::default());
        assert_eq!(lyrics.picks.get("new12345678").source, Some(Source::Lrclib));
        assert_eq!(
            lyrics.picks.get("new12345678").record.as_deref(),
            Some("77")
        );
        assert_eq!(lyrics.fetch_gen, 9);
        assert_eq!(lyrics.keep_queue.len(), 1);
        assert_eq!(lyrics.keep_queue[0].id, "queued12345");
        assert_eq!(
            lyrics.keeping.as_ref().map(|(id, _)| id.as_str()),
            Some("keep1234567")
        );
        assert!(!keep_task.is_finished());
        keep_task.abort();
    }

    #[test]
    fn find_lyric_line_matches_partition_point_and_drift_gates_clock() {
        let starts = [1.0, 4.0, 4.0, 9.0];
        for pos in [0.0, 1.0, 2.5, 4.0, 6.0, 9.0, 12.0] {
            let expected = starts.partition_point(|&s| s <= pos);
            for last in -1..=starts.len() as i32 {
                assert_eq!(find_lyric_line(&starts, pos, last), expected);
            }
        }

        let t0 = Instant::now();
        let anchor = Some((t0, 2.0, 1.0, 5.0));
        assert!(!should_push_clock(
            anchor,
            false,
            t0 + Duration::from_millis(250),
            2.26,
            1.0,
            5.0
        ));
        assert!(should_push_clock(
            anchor,
            false,
            t0 + Duration::from_millis(250),
            2.30,
            1.0,
            5.0
        ));
        // Crossing `until` pushes once to stop Slint's timer, then stays quiet until line change.
        assert!(should_push_clock(
            anchor,
            false,
            t0 + Duration::from_secs(3),
            5.1,
            1.0,
            5.0
        ));
        let past = Some((t0 + Duration::from_secs(3), 5.1, 1.0, 5.0));
        assert!(!should_push_clock(
            past,
            false,
            t0 + Duration::from_secs(4),
            6.1,
            1.0,
            5.0
        ));
        assert!(should_push_clock(
            past,
            true,
            t0 + Duration::from_secs(4),
            6.1,
            1.0,
            8.0
        ));
    }
}
