//! YouTube's lyrics, or another site's better ones that agree with them:
//! word timing first, then timed lines, as the iOS app picks them.

pub(crate) mod captions;
mod formats;
pub mod hub;
pub(crate) mod matching;
pub mod search;
mod site_cache;
mod sites;
pub mod translate;
mod uncensor;
mod youtube;

use std::{
    borrow::Borrow,
    cell::Cell,
    collections::{BTreeMap, HashSet},
    ops::{Range, RangeInclusive},
    pin::Pin,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

pub(super) use youtube::{AndroidLyricsOutcome, ai_labelled, fetch as fetch_android};

use super::Track;

/// Drops the lyrics sites' expired answers while the app is idle.
pub(super) fn trim_caches() {
    hub::trim_cache();
    sites::trim_cache();
}

/// Fills in a missing track duration from a known decoded length, skipping a `/next` length lookup.
pub fn with_known_duration(mut track: Track, duration_secs: Option<f64>) -> Track {
    if track.duration.is_none()
        && let Some(secs) = duration_secs.filter(|s| s.is_finite() && *s >= 1.0)
    {
        track.duration = Some(secs.round() as u32);
    }
    track
}

/// Kept beside a download as JSON.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "LyricsWire")]
pub struct Lyrics {
    pub lines: Vec<String>,
    /// Each line's start in seconds when synced, else empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub starts: Vec<f64>,
    /// Each line's end where every line has one, else empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ends: Vec<f64>,
    /// Each line's words when sung word by word, else empty; a line may still
    /// have none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub words: Vec<Vec<Word>>,
    /// Each line's translation, `""` where it has none; empty without any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub translations: Vec<String>,
    /// Each line in Latin letters, likewise.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub romanised: Vec<String>,
    /// A duet's second singer's lines, by index, drawn on the right.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trailing: Vec<usize>,
    /// Each line's background vocals, sung apart from its words, `""` where
    /// it has none; empty without any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub background: Vec<String>,
    /// Their words, likewise.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub background_words: Vec<Vec<Word>>,
    /// Where they come from, such as "Source: Musixmatch".
    pub source: String,
    /// The other form of each line with a censored word, so the setting can
    /// flip them without a refetch.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub refills: BTreeMap<usize, String>,
    /// Whether `lines` hold the filled-in forms.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub filled: bool,
}

// Compact byte slice into a line's text with f32 start/end seconds (zero heap allocs).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Word {
    pub byte_start: u16,
    pub byte_end: u16,
    pub start: f32,
    pub end: f32,
}

impl Serialize for Word {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        (self.byte_start, self.byte_end, self.start, self.end).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Word {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Tuple((u16, u16, f32, f32)),
            Compact(WordStruct),
        }
        Ok(match Repr::deserialize(deserializer)? {
            Repr::Tuple((byte_start, byte_end, start, end)) => Self {
                byte_start,
                byte_end,
                start,
                end,
            },
            Repr::Compact(w) => Self {
                byte_start: w.byte_start,
                byte_end: w.byte_end,
                start: w.start,
                end: w.end,
            },
        })
    }
}

impl Word {
    // Returns this word's slice of `line`, or empty if the byte bounds are invalid.
    pub fn text<'a>(&self, line: &'a str) -> &'a str {
        line.get(usize::from(self.byte_start)..usize::from(self.byte_end))
            .unwrap_or("")
    }
}

#[derive(Deserialize)]
struct WordStruct {
    byte_start: u16,
    byte_end: u16,
    start: f32,
    end: f32,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum WordWire {
    Tuple((u16, u16, f32, f32)),
    Compact(WordStruct),
    Legacy { text: String, start: f64, end: f64 },
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct LyricsWire {
    lines: Vec<String>,
    starts: Vec<f64>,
    ends: Vec<f64>,
    words: Vec<Vec<WordWire>>,
    translations: Vec<String>,
    romanised: Vec<String>,
    trailing: Vec<usize>,
    background: Vec<String>,
    background_words: Vec<Vec<WordWire>>,
    source: String,
    refills: BTreeMap<usize, String>,
    filled: bool,
}

// Decodes compact byte-slice and legacy cached JSON words, clearing all-empty tables.
fn decode_words(lines: &[String], wire: Vec<Vec<WordWire>>) -> Vec<Vec<Word>> {
    let mut decoded: Vec<Vec<Word>> = wire
        .into_iter()
        .enumerate()
        .map(|(i, row)| {
            let Some(line) = lines.get(i) else {
                return Vec::new();
            };
            let mut cursor = 0usize;
            let mut out = Vec::with_capacity(row.len());
            for item in row {
                let word = match item {
                    WordWire::Tuple((byte_start, byte_end, start, end))
                    | WordWire::Compact(WordStruct {
                        byte_start,
                        byte_end,
                        start,
                        end,
                    }) => {
                        let lo = usize::from(byte_start);
                        let hi = usize::from(byte_end);
                        if lo <= hi
                            && hi <= line.len()
                            && line.is_char_boundary(lo)
                            && line.is_char_boundary(hi)
                        {
                            if lo == hi {
                                continue;
                            }
                            Word {
                                byte_start,
                                byte_end,
                                start,
                                end,
                            }
                        } else {
                            return Vec::new();
                        }
                    }
                    WordWire::Legacy { text, start, end } => {
                        if text.is_empty() {
                            continue;
                        }
                        let rest = &line[cursor..];
                        let Some(rel) = rest.find(&text) else {
                            return Vec::new();
                        };
                        let lo = cursor + rel;
                        let hi = lo + text.len();
                        cursor = hi;
                        let (Ok(byte_start), Ok(byte_end)) = (u16::try_from(lo), u16::try_from(hi))
                        else {
                            return Vec::new();
                        };
                        Word {
                            byte_start,
                            byte_end,
                            start: start as f32,
                            end: end as f32,
                        }
                    }
                };
                out.push(word);
            }
            out
        })
        .collect();
    if decoded.iter().all(Vec::is_empty) {
        decoded.clear();
    }
    decoded
}

impl From<LyricsWire> for Lyrics {
    fn from(wire: LyricsWire) -> Self {
        let words = decode_words(&wire.lines, wire.words);
        let background_words = decode_words(&wire.background, wire.background_words);
        Self {
            lines: wire.lines,
            starts: wire.starts,
            ends: wire.ends,
            words,
            translations: wire.translations,
            romanised: wire.romanised,
            trailing: wire.trailing,
            background: wire.background,
            background_words,
            source: wire.source,
            refills: wire.refills,
            filled: wire.filled,
        }
    }
}

/// Saved in English for embedded local-file lyrics; the UI translates it.
pub const FROM_FILE: &str = "From your file";
pub const MAX_SHARED: usize = 5;
/// Before the first shared line and after the last, so clips don't cut mid-word.
pub const CLIP_LEAD: f64 = 0.5;
pub const CLIP_TAIL: f64 = 1.5;
/// Longer clips are cut, as stories and chats cap them.
pub const CLIP_CAP: f64 = 30.0;

/// A blank or "♪" line, a break between sung ones.
pub fn is_break(line: &str) -> bool {
    !line.chars().any(char::is_alphanumeric)
}

/// Splits on `\r\n`, `\n` or bare `\r`, keeping blank lines between verses.
fn split_lines(body: &str) -> Vec<String> {
    let body = body.strip_prefix('\u{FEFF}').unwrap_or(body);
    let body = body
        .strip_suffix("\r\n")
        .or_else(|| body.strip_suffix('\n'))
        .or_else(|| body.strip_suffix('\r'))
        .unwrap_or(body);
    if body.is_empty() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut rest = body;
    while let Some(i) = rest.find(['\r', '\n']) {
        lines.push(rest[..i].to_owned());
        rest = if rest[i..].starts_with("\r\n") {
            &rest[i + 2..]
        } else {
            &rest[i + 1..]
        };
    }
    lines.push(rest.to_owned());
    lines
}

/// Sung spans paired with whether each span ends on a real word timestamp.
#[derive(Debug, Clone, PartialEq)]
pub struct SungDetail {
    pub spans: Vec<Range<f64>>,
    pub exact_ends: Vec<bool>,
}

impl Lyrics {
    /// Keeps the blank lines between verses.
    pub fn plain(body: &str, source: String) -> Self {
        Self {
            lines: split_lines(body),
            source,
            ..Self::default()
        }
    }

    /// A file's lyrics tags: the first timed LRC wins, else the first plain text.
    pub fn from_embedded(texts: &[String]) -> Option<Self> {
        if let Some(timed) = texts
            .iter()
            .find_map(|text| formats::lrc(text, FROM_FILE).filter(Self::within_limits))
        {
            return Some(timed);
        }
        let plain = texts.iter().find(|text| !text.trim().is_empty())?;
        let lyrics = Self::plain(plain, FROM_FILE.to_owned());
        lyrics.within_limits().then_some(lyrics)
    }

    pub fn is_synced(&self) -> bool {
        !self.starts.is_empty() && self.starts.len() == self.lines.len()
    }

    pub fn is_word_synced(&self) -> bool {
        self.is_synced() && self.words.len() == self.lines.len()
    }

    /// Within the lines and words any site's may have, as the panel builds
    /// them all.
    pub fn within_limits(&self) -> bool {
        let words = self.words.iter().chain(&self.background_words);
        self.lines.len() <= formats::MAX_LINES
            && words.map(Vec::len).sum::<usize>() <= formats::MAX_WORDS
            && self
                .refills
                .iter()
                .all(|(&i, alt)| i < self.lines.len() && alt.len() <= usize::from(u16::MAX))
    }

    /// Line `i`'s background vocals' words, sung in time with its own.
    pub fn background_words(&self, i: usize) -> &[Word] {
        match self.background_words.get(i) {
            Some(words) if self.is_synced() => words,
            _ => &[],
        }
    }

    /// Where synced line `i` stops: its end, at most `LINE_SECS` and never past the next.
    pub fn line_end(&self, i: usize) -> f64 {
        let Some(&start) = self.starts.get(i) else {
            return 0.0;
        };
        let next = self.starts.get(i + 1).copied().unwrap_or(f64::INFINITY);
        // YouTube's ends often run on to the next line, across a break.
        let end = match self.ends.get(i) {
            Some(&end) if self.ends.len() == self.lines.len() && end > start => end,
            _ => f64::INFINITY,
        };
        end.min(start + LINE_SECS).min(next).max(start)
    }

    /// The lines a share can pick, as a break can't be.
    pub fn pickable(&self) -> Vec<usize> {
        (0..self.lines.len())
            .filter(|&i| !is_break(&self.lines[i]))
            .collect()
    }

    /// Where a pick starts: `current`, the next sung line after a break, or the last.
    pub fn pick_start(&self, current: Option<usize>) -> Option<usize> {
        let pickable = self.pickable();
        let from = current.unwrap_or(0);
        pickable
            .iter()
            .copied()
            .find(|&i| i >= from)
            .or_else(|| pickable.last().copied())
    }

    /// Tapping `index` in a break-free list with `run` picked: drops an end,
    /// extends up to `MAX_SHARED`, or starts afresh.
    pub fn pick_run(index: usize, run: RangeInclusive<usize>) -> RangeInclusive<usize> {
        let (low, high) = (*run.start(), *run.end());
        if low > high {
            return index..=index;
        }
        if low < high && index == low {
            (index + 1)..=high
        } else if low < high && index == high {
            low..=(index - 1)
        } else if index + 1 == low {
            index..=high.min(index + MAX_SHARED - 1)
        } else if index == high + 1 {
            low.max(index.saturating_sub(MAX_SHARED - 1))..=index
        } else {
            index..=index
        }
    }

    /// Tapping `index` with `run` picked: drops an end, extends up to `MAX_SHARED`,
    /// or starts afresh; breaks are skipped and never counted.
    pub fn picking(&self, index: usize, run: RangeInclusive<usize>) -> RangeInclusive<usize> {
        let pickable = self.pickable();
        let Some(tapped) = pickable.iter().position(|&i| i == index) else {
            return run;
        };
        let (Some(low), Some(high)) = (
            pickable.iter().position(|&i| i == *run.start()),
            pickable.iter().position(|&i| i == *run.end()),
        ) else {
            return index..=index;
        };
        if low > high {
            return index..=index;
        }
        let next = Self::pick_run(tapped, low..=high);
        pickable[*next.start()]..=pickable[*next.end()]
    }

    /// Song seconds a synced run's clip spans, with lead-in and tail, capped at `CLIP_CAP`.
    pub fn clip(&self, run: RangeInclusive<usize>) -> Option<Range<f64>> {
        if !self.is_synced() || run.start() > run.end() {
            return None;
        }
        let lo = *run.start();
        let hi = (*run.end()).min(self.lines.len().saturating_sub(1));
        if lo > hi {
            return None;
        }
        let mut sung = (lo..=hi).filter(|&i| !is_break(&self.lines[i]));
        let first = sung.next()?;
        let last = sung.next_back().unwrap_or(first);
        let start = (self.starts[first] - CLIP_LEAD).max(0.0);
        let end = self
            .words
            .get(last)
            .filter(|w| !w.is_empty())
            .and_then(|words| words.iter().map(|w| f64::from(w.end)).reduce(f64::max))
            .unwrap_or_else(|| self.line_end(last))
            + CLIP_TAIL;
        // Never empty, even from words timed before their line.
        Some(start..end.max(start + CLIP_TAIL).min(start + CLIP_CAP))
    }

    /// Synced line `i`'s words, else its text spread over its time by length.
    pub fn timed_words(&self, i: usize) -> Vec<Word> {
        if !self.is_synced() || i >= self.lines.len() {
            return Vec::new();
        }
        if let Some(words) = self.words.get(i).filter(|w| !w.is_empty()) {
            return words.clone();
        }
        Self::spread(&self.lines[i], self.starts[i], self.line_end(i))
    }

    /// Words keep their trailing spaces; unspaced lines split by grapheme cluster.
    pub fn spread(line: &str, start: f64, end: f64) -> Vec<Word> {
        if line.is_empty() || line.len() > usize::from(u16::MAX) {
            return Vec::new();
        }
        let spaced = line.chars().any(char::is_whitespace);
        let mut pieces: Vec<(usize, usize, usize)> = Vec::new();
        let mut total = 0usize;
        let mut prev_space = false;
        let mut after_zwj = false;
        let mut ri_odd = false;
        for (byte_idx, ch) in line.char_indices() {
            let next_byte = byte_idx + ch.len_utf8();
            let is_ri = ('\u{1F1E6}'..='\u{1F1FF}').contains(&ch);
            let cluster_ext =
                after_zwj || ch == '\u{200D}' || extends_cluster(ch) || (is_ri && ri_odd);
            let join = if spaced {
                !pieces.is_empty() && (!prev_space || ch.is_whitespace())
            } else {
                !pieces.is_empty() && cluster_ext
            };
            if join && let Some(last) = pieces.last_mut() {
                last.1 = next_byte;
                if spaced && !cluster_ext {
                    last.2 += 1;
                    total += 1;
                }
            } else {
                pieces.push((byte_idx, next_byte, 1));
                total += 1;
            }
            prev_space = ch.is_whitespace();
            after_zwj = ch == '\u{200D}';
            ri_odd = is_ri && !ri_odd;
        }
        let total = total as f64;
        let span = end - start;
        let mut done = 0usize;
        pieces
            .into_iter()
            .map(|(lo, hi, count)| {
                let from = start + span * done as f64 / total;
                done += count;
                Word {
                    byte_start: lo as u16,
                    byte_end: hi as u16,
                    start: from as f32,
                    end: (start + span * done as f64 / total) as f32,
                }
            })
            .collect()
    }

    /// Sung spans, sorted and merged: word timing where present, else each
    /// line to its end, at most `LINE_SECS` and never past the next; `None`
    /// if untimed.
    pub fn sung(&self) -> Option<Vec<Range<f64>>> {
        self.sung_detail().map(|detail| detail.spans)
    }

    /// Sung spans paired with whether each span ends on a real word timestamp.
    pub fn sung_detail(&self) -> Option<SungDetail> {
        if !self.is_synced() {
            return None;
        }
        let mut raw: Vec<(f64, f64, bool)> = Vec::with_capacity(self.lines.len());
        let mut sorted = true;
        let mut prev_start = f64::NEG_INFINITY;
        let mut add = |start: f64, end: f64, exact: bool| {
            if !start.is_finite() || !end.is_finite() || start >= end {
                return;
            }
            if start < prev_start {
                sorted = false;
            }
            prev_start = start;
            raw.push((start, end, exact));
        };
        for (i, (line, &start)) in self.lines.iter().zip(&self.starts).enumerate() {
            // Background vocals are sung too, so no blend cuts them.
            for w in self.background_words(i) {
                add(f64::from(w.start), f64::from(w.end), true);
            }
            match self.words.get(i).filter(|w| !w.is_empty()) {
                Some(words) => {
                    let (last, init) = words.split_last().expect("non-empty line words");
                    for w in init {
                        add(f64::from(w.start), f64::from(w.end), true);
                    }
                    // Only an open Enhanced LRC final word falls back to `line_end(i)` past a normal syllable.
                    let open_held = self.ends.is_empty()
                        && f64::from(last.end) - f64::from(last.start) > 1.5
                        && last.end == self.line_end(i) as f32;
                    add(f64::from(last.start), f64::from(last.end), !open_held);
                }
                // A blank or "♪" line is a break, which still ends the one before.
                None if !is_break(line) => add(start, self.line_end(i), false),
                None => {}
            }
        }
        if raw.is_empty() {
            return None;
        }
        if !sorted {
            raw.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        }
        let cap = raw.len().min(self.lines.len());
        let mut spans: Vec<Range<f64>> = Vec::with_capacity(cap);
        let mut exact_ends: Vec<bool> = Vec::with_capacity(cap);
        for (start, end, exact) in raw {
            if let Some(last) = spans.last_mut()
                && start - last.end < SUNG_GAP_SECS
            {
                if end > last.end {
                    last.end = end;
                    *exact_ends.last_mut().unwrap() = exact;
                } else if end == last.end && exact {
                    *exact_ends.last_mut().unwrap() = true;
                }
            } else {
                spans.push(start..end);
                exact_ends.push(exact);
            }
        }
        (!spans.is_empty()).then_some(SungDetail { spans, exact_ends })
    }
}

/// Where lyrics come from, in the order the panel offers them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    YouTube,
    BetterLyrics,
    SpicyLyrics,
    LrcRed,
    QqMusic,
    KuGou,
    Lrclib,
    NetEase,
    Captions,
}

impl Source {
    const SITES: [Self; 8] = [
        Self::BetterLyrics,
        Self::SpicyLyrics,
        Self::LrcRed,
        Self::QqMusic,
        Self::KuGou,
        Self::Lrclib,
        Self::NetEase,
        Self::Captions,
    ];

    /// By the label the sites' lyrics are given; `None` for a local file's own.
    pub fn of(lyrics: &Lyrics) -> Option<Self> {
        if lyrics.source == FROM_FILE {
            return None;
        }
        Some(
            Self::SITES
                .into_iter()
                .find(|site| lyrics.source == site.label())
                .unwrap_or(Self::YouTube),
        )
    }

    /// The label its lyrics are given.
    const fn label(self) -> &'static str {
        match self {
            Self::YouTube => "Source: YouTube",
            Self::BetterLyrics => "Source: Better Lyrics",
            Self::SpicyLyrics => "Source: Spicy Lyrics",
            Self::LrcRed => "Source: lrc.red",
            Self::QqMusic => "Source: QQ Music",
            Self::KuGou => "Source: KuGou",
            Self::Lrclib => "Source: LRCLIB",
            Self::NetEase => "Source: NetEase Cloud Music",
            Self::Captions => "Source: YouTube captions",
        }
    }

    pub fn name(self) -> &'static str {
        &self.label()["Source: ".len()..]
    }
}

/// Combining marks, variation selectors and emoji modifiers that attach to the preceding char.
fn extends_cluster(c: char) -> bool {
    matches!(
        c as u32,
        0x0300..=0x036F
            | 0x0483..=0x0489
            | 0x0591..=0x05BD
            | 0x05BF
            | 0x05C1..=0x05C2
            | 0x05C4..=0x05C5
            | 0x05C7
            | 0x0610..=0x061A
            | 0x064B..=0x065F
            | 0x0670
            | 0x06D6..=0x06ED
            | 0x0900..=0x0903
            | 0x093A..=0x094F
            | 0x0951..=0x0957
            | 0x0962..=0x0963
            | 0x0981..=0x0983
            | 0x09BC
            | 0x09BE..=0x09CD
            | 0x09D7
            | 0x09E2..=0x09E3
            | 0x0E31
            | 0x0E34..=0x0E3A
            | 0x0E47..=0x0E4E
            | 0x0EB1
            | 0x0EB4..=0x0EBC
            | 0x0EC8..=0x0ECD
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x20D0..=0x20FF
            | 0x3099..=0x309A
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
            | 0x1F3FB..=0x1F3FF
            | 0xE0020..=0xE007F
            | 0xE0100..=0xE01EF
    )
}

/// `source`'s lyrics among those `find` gave, else the first not reported `wrong`.
pub fn picked<'a, L: Borrow<Lyrics>>(
    found: &'a [L],
    source: Option<Source>,
    wrong: &HashSet<Source>,
) -> Option<&'a L> {
    source
        .and_then(|source| {
            found
                .iter()
                .find(|l| Source::of(L::borrow(l)) == Some(source))
        })
        .or_else(|| {
            found
                .iter()
                .find(|l| Source::of(L::borrow(l)).is_none_or(|s| !wrong.contains(&s)))
        })
}

/// How long a line counts as sung at most, in seconds.
const LINE_SECS: f64 = 5.0;
/// Sung spans closer than this are one, as a breath isn't a gap.
const SUNG_GAP_SECS: f64 = 0.6;

/// A song's lyrics as `find` found them.
#[derive(Debug, Default)]
pub struct Found {
    /// YouTube's, or another site's that agree with them, first, then the
    /// rest that agree, one per source.
    pub lyrics: Vec<Lyrics>,
    /// No source that could change the choice went unasked, as the hub
    /// answered.
    pub whole: bool,
    /// Fetched while a lyrics host was on hold or the hub pass was renewing,
    /// so it isn't kept.
    pub provisional: bool,
}

fn source_held_since(host: &str, start: Instant) -> bool {
    crate::http::held_since(host, start) || (host == hub::HOST && hub::missed_since(start))
}

#[cfg(test)]
async fn find_excluding(
    track: &Track,
    own: impl Future<Output = super::Result<Option<Lyrics>>>,
    excluding: &HashSet<Source>,
) -> super::Result<Found> {
    find_with_existing(track, own, || async { Some(None) }, Vec::new(), excluding).await
}

struct Existing {
    own: Option<Lyrics>,
    apple: Vec<Lyrics>,
    others: Vec<Lyrics>,
    captions: Option<Lyrics>,
}

fn split_existing(
    existing: Vec<Lyrics>,
    excluding: &HashSet<Source>,
) -> (Existing, HashSet<Source>) {
    let mut out = Existing {
        own: None,
        apple: Vec::new(),
        others: Vec::new(),
        captions: None,
    };
    let mut skip = excluding.clone();
    for item in existing {
        let Some(source) = Source::of(&item) else {
            continue;
        };
        if excluding.contains(&source) {
            continue;
        }
        skip.insert(source);
        match source {
            Source::YouTube => {
                if out.own.is_none() {
                    out.own = Some(item);
                }
            }
            Source::BetterLyrics | Source::SpicyLyrics | Source::LrcRed => {
                out.apple.push(item);
            }
            Source::QqMusic | Source::KuGou | Source::Lrclib | Source::NetEase => {
                out.others.push(item);
            }
            Source::Captions => {
                if out.captions.is_none() {
                    out.captions = Some(item);
                }
            }
        }
    }
    (out, skip)
}

struct Sites<OFut, K, L, R, N, H> {
    other: OFut,
    kugou: K,
    lrclib: L,
    lrc_red: R,
    netease: N,
    held_since: H,
    kugou_as_given: bool,
}

async fn ask_if<F, Fut>(wanted: bool, ask: F) -> Option<Option<Lyrics>>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Option<Option<Lyrics>>>,
{
    if wanted { ask().await } else { Some(None) }
}

/// `None` when the captions request failed, so the answer isn't kept as whole.
async fn resolve_captions<CFut>(
    excluding: &HashSet<Source>,
    existing: Option<Lyrics>,
    captions: impl FnOnce() -> CFut,
) -> Option<Option<Lyrics>>
where
    CFut: Future<Output = Option<Option<Lyrics>>>,
{
    if excluding.contains(&Source::Captions) {
        return Some(None);
    }
    match existing.filter(Lyrics::within_limits) {
        Some(cached) => Some(Some(cached)),
        None => captions()
            .await
            .map(|found| found.filter(Lyrics::within_limits)),
    }
}

/// Finds lyrics while skipping `excluding` and reusing already-fetched `existing` ones.
pub(super) async fn find_with_existing<CFut>(
    track: &Track,
    own: impl Future<Output = super::Result<Option<Lyrics>>>,
    captions: impl FnOnce() -> CFut,
    existing: Vec<Lyrics>,
    excluding: &HashSet<Source>,
) -> super::Result<Found>
where
    CFut: Future<Output = Option<Option<Lyrics>>>,
{
    let (existing, skip) = split_existing(existing, excluding);
    // a music video's timing is its own, so only YouTube and its captions fit
    if track.video {
        let youtube = match existing.own {
            Some(cached) => Some(cached),
            None => own.await?,
        };
        let own = (!excluding.contains(&Source::YouTube))
            .then_some(youtube)
            .flatten();
        let chosen = match own {
            Some(lyrics) => Some(Some(lyrics)),
            None => resolve_captions(excluding, existing.captions, captions).await,
        };
        // A failed captions request isn't kept, so a later play asks again.
        return Ok(Found {
            whole: excluding.is_empty() && chosen.is_some(),
            provisional: chosen.is_none(),
            lyrics: Vec::from_iter(chosen.flatten()),
        });
    }
    let sites = Sites {
        other: other_sites(track, &skip),
        kugou: || within(Duration::from_secs(4), sites::kugou(track)),
        lrclib: || within(Duration::from_secs(7), sites::lrclib(track)),
        lrc_red: || within(LRC_RED_WITHIN, sites::lrc_red(track)),
        netease: || within(Duration::from_secs(4), sites::netease(track)),
        held_since: source_held_since,
        kugou_as_given: sites::kugou_searches_as_given(track),
    };
    find_song(own, captions, existing, &skip, excluding, sites).await
}

async fn find_song<CFut, OFut, K, KFut, L, LFut, R, RFut, N, NFut, H>(
    own: impl Future<Output = super::Result<Option<Lyrics>>>,
    captions: impl FnOnce() -> CFut,
    existing: Existing,
    skip: &HashSet<Source>,
    excluding: &HashSet<Source>,
    sites: Sites<OFut, K, L, R, N, H>,
) -> super::Result<Found>
where
    CFut: Future<Output = Option<Option<Lyrics>>>,
    OFut: Future<Output = (hub::Found, Option<Option<Lyrics>>)>,
    K: FnOnce() -> KFut,
    KFut: Future<Output = Option<Option<Lyrics>>>,
    L: FnOnce() -> LFut,
    LFut: Future<Output = Option<Option<Lyrics>>>,
    R: FnOnce() -> RFut,
    RFut: Future<Output = Option<Option<Lyrics>>>,
    N: FnOnce() -> NFut,
    NFut: Future<Output = Option<Option<Lyrics>>>,
    H: Fn(&'static str, Instant) -> bool,
{
    let fetch_start = Instant::now();
    let Existing {
        own: existing_own,
        apple: existing_apple,
        others: existing_others,
        captions: existing_captions,
    } = existing;
    let Sites {
        other,
        kugou,
        lrclib,
        lrc_red,
        netease,
        held_since,
        kugou_as_given,
    } = sites;
    let own_fut = async {
        match existing_own {
            Some(cached) => Ok(Some(cached)),
            None => own.await,
        }
    };
    let other_fut = async { Ok::<_, String>(other.await) };
    // YouTube runs even when reported wrong so offline errors still surface
    let (youtube, (found, early_lrc_red)) = tokio::try_join!(own_fut, other_fut)?;
    let own = (!excluding.contains(&Source::YouTube))
        .then_some(youtube)
        .flatten();
    let reference = own.as_ref().map(matching::Reference::new);
    let agree = |lyrics: &Lyrics| checked(lyrics, reference.as_ref());
    let mut settled_check: Option<bool> = None;
    let mut check_hub = |lyrics: &Lyrics| -> bool {
        let ok = agree(lyrics);
        if found.settled && settled_check.is_none() && lyrics.is_word_synced() {
            settled_check = Some(ok);
        }
        ok
    };
    let early_lrc_red_missed = early_lrc_red.is_none();
    let mut apple: Vec<_> = existing_apple.into_iter().filter(agree).collect();
    apple.extend(found.apple.into_iter().filter(&mut check_hub));
    apple.extend(early_lrc_red.flatten().filter(agree));
    let mut others: Vec<_> = existing_others.into_iter().filter(agree).collect();
    others.extend(found.others.into_iter().filter(&mut check_hub));
    // the hub stopped on word timing, so later sites stay unheard unless it agrees
    let settled = !found.settled || settled_check.unwrap_or(false);
    let mut agreed = apple.iter().chain(&others);
    let has_synced =
        own.as_ref().is_some_and(Lyrics::is_synced) || agreed.clone().any(Lyrics::is_synced);
    // KuGou only runs for missing word timing when YouTube can vouch for it
    let wants_words = own.is_some() && !agreed.any(Lyrics::is_word_synced);
    // nor when the hub already heard KuGou come up empty for the same search
    let kugou_missed_in_hub = found.asked_kugou_miss && kugou_as_given;
    // LRCLIB and NetEase only fill in missing line timing
    let wants_lines = !has_synced && !found.asked_lrclib;
    // lrc.red runs in wave 2 if the hub stopped early on disagreeing word timing
    let wants_lrc_red = wants_words && !found.asked_lrc_red;
    let (kugou, lrclib, lrc_red, netease) = tokio::join!(
        ask_if(
            wants_words && !kugou_missed_in_hub && !skip.contains(&Source::KuGou),
            kugou
        ),
        ask_if(wants_lines && !skip.contains(&Source::Lrclib), lrclib),
        ask_if(wants_lrc_red && !skip.contains(&Source::LrcRed), lrc_red),
        ask_if(!has_synced && !skip.contains(&Source::NetEase), netease),
    );
    let (kugou_missed, lrclib_missed, netease_missed) =
        (kugou.is_none(), lrclib.is_none(), netease.is_none());
    let lrc_red_missed = early_lrc_red_missed || lrc_red.is_none();
    let (kugou, lrclib, netease) = (kugou.flatten(), lrclib.flatten(), netease.flatten());
    others.extend([kugou, lrclib, netease].into_iter().flatten().filter(agree));
    apple.extend(lrc_red.flatten().filter(agree));
    let has_synced_after = has_synced || apple.iter().chain(&others).any(Lyrics::is_synced);
    let held = |host| held_since(host, fetch_start);
    let kugou_held = || held(sites::KUGOU_SEARCH_HOST) || held(sites::KUGOU_LYRIC_HOST);
    // Once the hub answered, a site that failed without being on hold is let off, or every replay
    // would fetch the hub again; lrc.red and the line sites only once synced lyrics are in.
    let all_asked_ok = found.answered
        && settled
        && (!kugou_missed || !kugou_held())
        && (!lrc_red_missed || (has_synced_after && !held(sites::LRC_RED_HOST)))
        && (!lrclib_missed || (has_synced_after && !held(sites::LRCLIB_HOST)))
        && (!netease_missed || (has_synced_after && !held(sites::NETEASE_HOST)));
    let mut whole = all_asked_ok && excluding.is_empty();
    let mut provisional = !all_asked_ok
        && ((!found.answered && held(hub::HOST))
            || (lrc_red_missed && held(sites::LRC_RED_HOST))
            || (kugou_missed && kugou_held())
            || (lrclib_missed && held(sites::LRCLIB_HOST))
            || (netease_missed && held(sites::NETEASE_HOST)));
    let mut lyrics = chosen(own, apple, others);
    uncensor::uncensor_all(&mut lyrics);
    // Captions only step in once the lyrics sites came up empty; a failed
    // request leaves nothing to keep, so a later play asks again.
    if lyrics.is_empty() {
        let cap = resolve_captions(excluding, existing_captions, captions).await;
        whole &= cap.is_some();
        provisional |= cap.is_none();
        lyrics.extend(cap.flatten());
    }
    Ok(Found {
        lyrics,
        whole,
        provisional,
    })
}

/// lrc.red can take three requests in turn.
const LRC_RED_WITHIN: Duration = Duration::from_secs(6);
/// Starts lrc.red alongside the hub if it takes this long to answer.
const HEDGE_AFTER: Duration = Duration::from_millis(1500);

/// The hub's lyrics, hedging with lrc.red after `HEDGE_AFTER` when the hub is
/// slow; both run alongside YouTube's.
async fn other_sites(
    track: &Track,
    excluding: &HashSet<Source>,
) -> (hub::Found, Option<Option<Lyrics>>) {
    other_sites_with(
        track,
        excluding,
        HEDGE_AFTER,
        || hub::lyrics(track, excluding),
        || within(LRC_RED_WITHIN, sites::lrc_red(track)),
    )
    .await
}

async fn other_sites_with<H, HFut, L, LFut>(
    track: &Track,
    excluding: &HashSet<Source>,
    hedge_after: Duration,
    hub: H,
    lrc_red: L,
) -> (hub::Found, Option<Option<Lyrics>>)
where
    H: FnOnce() -> HFut,
    HFut: Future<Output = Option<hub::Found>>,
    L: FnOnce() -> LFut,
    LFut: Future<Output = Option<Option<Lyrics>>>,
{
    let mut hub_fut = std::pin::pin!(hub());
    let mut hedge_sleep = std::pin::pin!(tokio::time::sleep(hedge_after));
    let mut lrc_red = Some(lrc_red);
    let mut lrc_fut: Option<Pin<Box<LFut>>> = None;
    let mut found: Option<hub::Found> = None;
    // Reported wrong stands as answered with none so lrc.red is never asked.
    let mut lrc_answer: Option<Option<Option<Lyrics>>> =
        excluding.contains(&Source::LrcRed).then_some(Some(None));
    let mut asked_lrc = lrc_answer.is_some();
    let mut hedge_armed = !asked_lrc;
    loop {
        enum Event {
            Hub(hub::Found),
            Slow,
            LrcRed(Option<Option<Lyrics>>),
        }
        let event = tokio::select! {
            answer = &mut hub_fut, if found.is_none() => Event::Hub(answer.unwrap_or_default()),
            () = &mut hedge_sleep, if hedge_armed => Event::Slow,
            answer = async {
                match lrc_fut.as_mut() {
                    Some(fut) => fut.as_mut().await,
                    None => std::future::pending().await,
                }
            }, if lrc_fut.is_some() => {
                lrc_fut = None;
                Event::LrcRed(answer)
            }
        };
        match event {
            Event::Hub(mut answer) => {
                hedge_armed = false;
                let asks = asks_lrc_red_now(&mut answer, track);
                // Dropping `lrc_fut` cancels an in-flight hedge; a failed hedge never spoils a word-synced win.
                if !asks && (matches!(lrc_answer, None | Some(None)) || answer.asked_lrc_red) {
                    if excluding.contains(&Source::LrcRed) {
                        answer.asked_lrc_red = true;
                    }
                    return (answer, Some(None));
                }
                found = Some(answer);
            }
            Event::Slow => {
                hedge_armed = false;
            }
            Event::LrcRed(answer) => {
                lrc_answer = Some(answer);
            }
        }
        if !asked_lrc {
            asked_lrc = true;
            hedge_armed = false;
            if let Some(start) = lrc_red.take() {
                lrc_fut = Some(Box::pin(start()));
            }
        }
        match (found, lrc_answer) {
            (Some(mut found), Some(lrc_answer)) => {
                found.asked_lrc_red = true;
                return (found, lrc_answer);
            }
            (f, l) => {
                found = f;
                lrc_answer = l;
            }
        }
    }
}

/// Keeps `asked_lrc_red` only where binimum, lrc.red, searched as lrc.red
/// would; asks it now only without Apple Music word timing.
fn asks_lrc_red_now(found: &mut hub::Found, track: &Track) -> bool {
    found.asked_lrc_red = found.asked_lrc_red && sites::lrc_red_searches_as_given(track);
    !found.asked_lrc_red && !found.apple.iter().any(Lyrics::is_word_synced)
}

/// `fetch`'s answer; `None` for a timeout, or for nothing found past a failed
/// request (held included).
async fn within<T>(
    deadline: Duration,
    fetch: impl Future<Output = Option<T>>,
) -> Option<Option<T>> {
    let fetch = sites::FAILED.scope(Cell::new(false), async {
        let found = fetch.await;
        (found, sites::FAILED.with(Cell::get))
    });
    let (found, failed) = tokio::time::timeout(deadline, fetch).await.ok()?;
    (found.is_some() || !failed).then_some(found)
}

/// Another site's lyrics agree with YouTube's, always the recording playing,
/// in mostly the same words in time, or stand where YouTube has none.
fn checked(other: &Lyrics, own: Option<&matching::Reference>) -> bool {
    other.within_limits() && own.is_none_or(|own| own.agrees(other))
}

/// Word timing, Apple Music's kind first; then timed lines, Apple Music's kind,
/// YouTube's, the others'; then YouTube's text, or any. Sites' come checked.
/// The choice leads the rest, each source's best once.
fn chosen(own: Option<Lyrics>, apple: Vec<Lyrics>, others: Vec<Lyrics>) -> Vec<Lyrics> {
    let split = apple.len();
    let mut sites = apple;
    sites.extend(others);
    let pick = sites.iter().position(Lyrics::is_word_synced).or_else(|| {
        let timed = |range: &[Lyrics]| range.iter().position(Lyrics::is_synced);
        timed(&sites[..split]).or_else(|| {
            if own.as_ref().is_some_and(Lyrics::is_synced) {
                None
            } else {
                timed(&sites[split..]).map(|i| split + i)
            }
        })
    });
    let first = match pick {
        Some(i) => Some(i),
        None if own.is_some() => None,
        // Any other site's before Apple Music's kind, which are untimed here.
        None if sites.len() > split => Some(split),
        None => (!sites.is_empty()).then_some(0),
    }
    .map(|i| sites.remove(i));
    // The choice is already its source's best, so is never replaced.
    let timing = |l: &Lyrics| (l.is_word_synced(), l.is_synced());
    let mut found: Vec<Lyrics> = Vec::new();
    for lyrics in first.into_iter().chain(own).chain(sites) {
        let source = Source::of(&lyrics);
        match found.iter_mut().find(|kept| Source::of(kept) == source) {
            Some(kept) if timing(&lyrics) > timing(kept) => *kept = lyrics,
            Some(_) => {}
            None => found.push(lyrics),
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lyrics(starts: &[f64], words: bool, source: &str) -> Lyrics {
        Lyrics {
            lines: vec!["Alpha".into(), "Beta".into()],
            starts: starts.to_vec(),
            words: if words {
                vec![
                    vec![Word {
                        byte_start: 0,
                        byte_end: 5,
                        start: 1.0,
                        end: 2.0,
                    }],
                    vec![Word {
                        byte_start: 0,
                        byte_end: 4,
                        start: 3.0,
                        end: 4.0,
                    }],
                ]
            } else {
                Vec::new()
            },
            source: source.into(),
            ..Lyrics::default()
        }
    }

    fn timed_lines(lines: &[&str], starts: &[f64], words: Vec<Vec<Word>>) -> Lyrics {
        Lyrics {
            lines: lines.iter().map(|&l| l.into()).collect(),
            starts: starts.to_vec(),
            words,
            ..Lyrics::default()
        }
    }

    fn words(spans: &[(f32, f32)]) -> Vec<Word> {
        spans
            .iter()
            .map(|&(start, end)| Word {
                byte_start: 0,
                byte_end: 0,
                start,
                end,
            })
            .collect()
    }

    #[test]
    fn sung_by_words_joins_those_a_breath_apart() {
        let lyrics = timed_lines(
            &["One", "Two", "Three"],
            &[1.0, 5.0, 20.0],
            vec![
                words(&[(1.0, 1.5), (1.9, 2.4), (3.1, 3.5)]),
                // Out of order, overlapping, and one ending before it starts.
                words(&[(6.0, 7.0), (5.0, 6.5), (9.0, 8.0)]),
                Vec::new(),
            ],
        );
        assert_eq!(
            lyrics.sung(),
            Some(vec![
                1.0..f64::from(2.4f32),
                f64::from(3.1f32)..3.5,
                5.0..7.0,
                20.0..25.0,
            ]),
            "a line without words is sung as a line"
        );
        assert_eq!(
            lyrics.sung_detail().map(|d| d.exact_ends),
            Some(vec![true, true, true, false])
        );
    }

    #[test]
    fn sung_detail_marks_synthetic_open_word_end_as_approximate() {
        // Open Enhanced LRC leaves `ends` empty, so a final word over 1.5 s at `line_end` isn't exact.
        let open_long = timed_lines(
            &["One"],
            &[10.0],
            vec![words(&[(10.0, 10.5), (10.5, 15.0)])],
        );
        assert_eq!(
            open_long.sung_detail().map(|d| d.exact_ends),
            Some(vec![false])
        );
        // Non-binary timestamps still match `line_end(i) as f32` for open Enhanced LRC ends.
        let open_frac = timed_lines(
            &["One"],
            &[10.1],
            vec![words(&[(10.1, 10.6), (10.6, 15.1)])],
        );
        assert_eq!(
            open_frac.sung_detail().map(|d| d.exact_ends),
            Some(vec![false])
        );
        // A short final word (<= 1.5 s) stays exact even when it lands on `line_end(i)`.
        let open_short = timed_lines(
            &["One", "♪"],
            &[10.0, 11.5],
            vec![words(&[(10.0, 10.5), (10.5, 11.5)]), Vec::new()],
        );
        assert_eq!(
            open_short.sung_detail().map(|d| d.exact_ends),
            Some(vec![true])
        );
        // Explicit line `ends` vouch for the timing, so even a long final word stays exact.
        let closed_long = Lyrics {
            ends: vec![15.0],
            ..timed_lines(
                &["One"],
                &[10.0],
                vec![words(&[(10.0, 10.5), (10.5, 15.0)])],
            )
        };
        assert_eq!(
            closed_long.sung_detail().map(|d| d.exact_ends),
            Some(vec![true])
        );
        // Merging across `SUNG_GAP_SECS` takes exactness from the latest end; ties count as exact.
        let mut tie_upgrade = Lyrics {
            ends: vec![15.0],
            ..timed_lines(&["One"], &[10.0], Vec::new())
        };
        tie_upgrade.background_words = vec![words(&[(12.0, 15.0)])];
        assert_eq!(
            tie_upgrade.sung_detail(),
            Some(SungDetail {
                spans: vec![10.0..15.0],
                exact_ends: vec![true],
            })
        );
        let mut earlier_exact = Lyrics {
            ends: vec![15.0],
            ..timed_lines(&["One"], &[10.0], Vec::new())
        };
        earlier_exact.background_words = vec![words(&[(10.2, 13.0)])];
        assert_eq!(
            earlier_exact.sung_detail(),
            Some(SungDetail {
                spans: vec![10.0..15.0],
                exact_ends: vec![false],
            })
        );
    }

    #[test]
    fn sung_by_lines_runs_to_the_next_at_most_a_while() {
        let lyrics = timed_lines(
            &["One", "♪", "Two", "Three"],
            &[0.0, 10.0, 12.0, 13.0],
            Vec::new(),
        );
        assert_eq!(lyrics.sung(), Some(vec![0.0..5.0, 12.0..18.0]));
    }

    #[test]
    fn sung_by_lines_ends_where_they_end() {
        let lyrics = Lyrics {
            // Shorter than the cap, longer, past the next line, and not after
            // its start.
            ends: vec![3.0, 11.0, 20.0, 40.0, 31.0, 34.0],
            ..timed_lines(
                &["One", "♪", "Two", "Three", "♪", "Four"],
                &[0.0, 10.0, 12.0, 22.0, 25.0, 35.0],
                Vec::new(),
            )
        };
        assert_eq!(
            lyrics.sung(),
            Some(vec![0.0..3.0, 12.0..17.0, 22.0..25.0, 35.0..40.0])
        );
    }

    #[test]
    fn sung_is_unknown_without_timing() {
        assert_eq!(Lyrics::plain("One\nTwo", String::new()).sung(), None);
        assert_eq!(Lyrics::default().sung(), None);
        assert_eq!(
            timed_lines(&["", "♪"], &[0.0, 4.0], Vec::new()).sung(),
            None
        );
    }

    #[test]
    fn chooses_other_sites_only_where_they_agree_with_youtube() {
        let youtube = lyrics(&[1.0, 3.0], false, "");
        let plain = lyrics(&[], false, "");
        let apple = lyrics(&[1.0, 3.0], true, "Source: lrc.red");
        let late = lyrics(&[5.0, 7.0], true, "Source: lrc.red");
        let other = Lyrics {
            lines: vec!["Gamma".into(), "Delta".into()],
            ..lyrics(&[1.0, 3.0], false, "Source: LRCLIB")
        };
        let community = lyrics(&[1.2, 3.2], false, "Source: LRCLIB");
        let lines = lyrics(&[1.1, 3.1], false, "Source: lrc.red");
        let kugou = lyrics(&[1.3, 3.3], true, "Source: KuGou");
        let pick = |own: &Lyrics, apple: &[&Lyrics], others: &[&Lyrics]| {
            let reference = matching::Reference::new(own);
            let keep = |list: &[&Lyrics]| {
                list.iter()
                    .filter(|l| checked(l, Some(&reference)))
                    .map(|&l| l.clone())
                    .collect()
            };
            chosen(Some(own.clone()), keep(apple), keep(others))
                .into_iter()
                .next()
        };
        assert_eq!(pick(&youtube, &[&apple], &[&kugou]), Some(apple.clone()));
        assert_eq!(
            pick(&youtube, &[&late], &[]),
            Some(youtube.clone()),
            "out of time"
        );
        assert_eq!(
            pick(&youtube, &[&plain], &[]),
            Some(youtube.clone()),
            "untimed never beats timed"
        );
        assert_eq!(
            pick(&youtube, &[&lines], &[&kugou]),
            Some(kugou.clone()),
            "words beat lines"
        );
        assert_eq!(pick(&youtube, &[&lines], &[]), Some(lines.clone()));
        assert_eq!(
            pick(&plain, &[], &[&kugou]),
            Some(kugou.clone()),
            "timing YouTube's words lack"
        );
        assert_eq!(
            pick(&plain, &[], &[&other]),
            Some(plain.clone()),
            "another song's"
        );
        assert_eq!(pick(&plain, &[], &[&community]), Some(community.clone()));
        assert_eq!(
            pick(&plain, &[], &[&plain]),
            Some(plain.clone()),
            "untimed adds nothing"
        );
        assert_eq!(
            chosen(None, vec![apple.clone()], vec![community.clone()]),
            [apple.clone(), community.clone()]
        );
        assert_eq!(
            chosen(None, Vec::new(), vec![plain.clone()]),
            std::slice::from_ref(&plain),
            "better than none"
        );
        assert_eq!(chosen(None, Vec::new(), Vec::new()), []);
        assert_eq!(
            chosen(
                Some(youtube.clone()),
                vec![lines.clone(), apple.clone()],
                vec![
                    lyrics(&[1.3, 3.3], false, "Source: KuGou"),
                    community.clone(),
                    kugou.clone()
                ]
            ),
            [apple, youtube, kugou, community],
            "the choice, then the rest, each source's best once"
        );
    }

    #[tokio::test]
    async fn a_site_timed_out_or_failing_goes_unanswered() {
        let soon = Duration::from_millis(1);
        let found = within(soon, async { Some(1) }).await;
        assert_eq!(found, Some(Some(1)));
        let miss = within(soon, async { None::<u8> }).await;
        assert_eq!(miss, Some(None), "a miss is an answer");
        let slow = within(soon, std::future::pending::<Option<u8>>()).await;
        assert_eq!(slow, None);
        let fail = |found| async move {
            sites::FAILED.with(|failed| failed.set(true));
            found
        };
        assert_eq!(within(soon, fail(None::<u8>)).await, None);
        assert_eq!(within(soon, fail(Some(1))).await, Some(Some(1)));
        let both = tokio::join!(
            within(soon, fail(None::<u8>)),
            within(soon, async { None::<u8> })
        );
        assert_eq!(both, (None, Some(None)), "each site's failures its own");
    }

    #[test]
    fn lyrics_kept_as_json_read_back_whole() {
        let found = vec![
            lyrics(&[1.0, 3.0], true, sites::KUGOU),
            Lyrics {
                translations: vec!["Alfa".into(), String::new()],
                ..lyrics(&[], false, "")
            },
        ];
        let json = serde_json::to_string(&found).unwrap();
        assert_eq!(serde_json::from_str::<Vec<Lyrics>>(&json).unwrap(), found);
        assert_eq!(
            serde_json::from_str::<Lyrics>("{}").unwrap(),
            Lyrics::default()
        );
        let older = r#"{"lines":["Alpha"],"starts":[1.0],"ends":[],"words":[],"translations":[],"romanised":[],"source":"S"}"#;
        assert_eq!(
            serde_json::from_str::<Lyrics>(older).unwrap(),
            Lyrics {
                source: "S".into(),
                ..timed_lines(&["Alpha"], &[1.0], Vec::new())
            },
            "saved before duets"
        );
        // Legacy cached word entries with inline strings still deserialize into compact byte slices.
        let legacy_words = r#"{"lines":["Alpha beta"],"starts":[1.0],"words":[[{"text":"Alpha ","start":1.0,"end":1.5},{"text":"beta","start":1.5,"end":2.0}]],"source":"S"}"#;
        let decoded: Lyrics = serde_json::from_str(legacy_words).unwrap();
        assert_eq!(
            decoded.words[0],
            [
                Word {
                    byte_start: 0,
                    byte_end: 6,
                    start: 1.0,
                    end: 1.5,
                },
                Word {
                    byte_start: 6,
                    byte_end: 10,
                    start: 1.5,
                    end: 2.0,
                },
            ]
        );
        assert_eq!(decoded.words[0][0].text(&decoded.lines[0]), "Alpha ");
        assert_eq!(decoded.words[0][1].text(&decoded.lines[0]), "beta");

        // All-empty or invalid word rows clear out so `is_word_synced` stays false.
        let bad_words = r#"{"lines":["Alpha"],"starts":[1.0],"words":[[{"byte_start":0,"byte_end":99,"start":1.0,"end":2.0}]],"background":["Echo"],"background_words":[[{"byte_start":0,"byte_end":0,"start":1.0,"end":2.0}]],"source":"S"}"#;
        let cleared: Lyrics = serde_json::from_str(bad_words).unwrap();
        assert!(cleared.words.is_empty());
        assert!(cleared.background_words.is_empty());
        assert!(!cleared.is_word_synced());
    }

    #[test]
    fn background_vocals_are_sung_too() {
        let lyrics = Lyrics {
            background_words: vec![words(&[(0.5, 0.9)]), Vec::new()],
            ..timed_lines(
                &["One", "Two"],
                &[1.0, 9.0],
                vec![words(&[(1.0, 2.0)]), Vec::new()],
            )
        };
        assert_eq!(lyrics.sung(), Some(vec![0.5..2.0, 9.0..14.0]));
    }

    #[test]
    fn picks_a_source_by_its_label_else_the_choice() {
        let found = [
            lyrics(&[], false, sites::KUGOU),
            lyrics(&[], false, "Source: Musixmatch"),
            lyrics(&[], false, sites::LRC_RED),
        ];
        let none = HashSet::new();
        let source = |found: Option<&Lyrics>| found.and_then(Source::of);
        assert_eq!(
            source(picked(&found, Some(Source::LrcRed), &none)),
            Some(Source::LrcRed)
        );
        assert_eq!(
            source(picked(&found, Some(Source::YouTube), &none)),
            Some(Source::YouTube)
        );
        assert_eq!(
            source(picked(&found, Some(Source::SpicyLyrics), &none)),
            Some(Source::KuGou),
            "one not found"
        );
        assert_eq!(source(picked(&found, None, &none)), Some(Source::KuGou));
        let wrong = HashSet::from([Source::KuGou]);
        assert_eq!(
            source(picked(&found, None, &wrong)),
            Some(Source::YouTube),
            "automatic skips sources reported wrong"
        );
        assert_eq!(
            source(picked(&found, Some(Source::KuGou), &wrong)),
            Some(Source::KuGou),
            "manual pick still chooses its source"
        );
        let all_wrong = HashSet::from([Source::KuGou, Source::YouTube, Source::LrcRed]);
        assert_eq!(picked(&found, None, &all_wrong), None);
        assert_eq!(picked::<Lyrics>(&[], None, &none), None);
        for (label, source) in [
            ("Source: Better Lyrics", Some(Source::BetterLyrics)),
            ("Source: Spicy Lyrics", Some(Source::SpicyLyrics)),
            ("Source: QQ Music", Some(Source::QqMusic)),
            ("Source: LRCLIB", Some(Source::Lrclib)),
            ("", Some(Source::YouTube)),
            (FROM_FILE, None),
        ] {
            assert_eq!(Source::of(&lyrics(&[], false, label)), source, "{label}");
        }
    }

    #[test]
    fn embedded_prefers_timed_lrc_else_first_plain() {
        let timed = Lyrics::from_embedded(&["Plain".into(), "[00:01.00]Timed".into()]).unwrap();
        assert!(timed.is_synced());
        assert_eq!(timed.lines, ["Timed"]);
        assert_eq!(timed.starts, [1.0]);
        assert_eq!(timed.source, FROM_FILE);
        assert_eq!(Source::of(&timed), None);

        let plain =
            Lyrics::from_embedded(&["\u{FEFF}One\rTwo\r\n\nThree".into(), "Other".into()]).unwrap();
        assert!(!plain.is_synced());
        assert_eq!(plain.lines, ["One", "Two", "", "Three"]);
        assert_eq!(plain.source, FROM_FILE);

        assert_eq!(Lyrics::from_embedded(&[]), None);
        assert_eq!(Lyrics::from_embedded(&["   ".into()]), None);
    }

    #[test]
    fn line_end_timed_words_picking_and_spread_handle_edge_cases_safely() {
        // Plain/unsynced and out-of-bounds indices never panic.
        let plain = Lyrics::plain("Hello world", String::new());
        assert_eq!(plain.line_end(0), 0.0);
        assert_eq!(plain.line_end(99), 0.0);
        assert!(plain.timed_words(0).is_empty());
        assert!(plain.timed_words(99).is_empty());

        let synced = timed_lines(&["a", "b"], &[10.0, 5.0], Vec::new());
        assert_eq!(synced.line_end(0), 10.0, "unsorted starts never invert");
        assert_eq!(synced.line_end(99), 0.0);
        assert!(synced.timed_words(99).is_empty());

        // Inverted range in picking resets cleanly instead of returning low > high.
        #[allow(clippy::reversed_empty_ranges)]
        let inverted = 2..=0;
        let shared = timed_lines(&["a", "b", "c"], &[1.0, 2.0, 3.0], Vec::new());
        assert_eq!(shared.picking(1, inverted.clone()), 1..=1);
        assert_eq!(Lyrics::pick_run(1, inverted), 1..=1);

        // Combining marks, variation selectors and ZWJ emoji stay intact as single Words.
        let nfd_line = "e\u{0301}a";
        let nfd = Lyrics::spread(nfd_line, 0.0, 2.0);
        assert_eq!(
            nfd.iter().map(|w| w.text(nfd_line)).collect::<Vec<_>>(),
            ["e\u{0301}", "a"]
        );
        assert_eq!((nfd[0].start, nfd[0].end), (0.0, 1.0));
        let emoji_line = "❤️👨‍👩‍👧歌";
        let emoji = Lyrics::spread(emoji_line, 0.0, 3.0);
        assert_eq!(
            emoji.iter().map(|w| w.text(emoji_line)).collect::<Vec<_>>(),
            ["❤️", "👨‍👩‍👧", "歌"]
        );
        assert_eq!((emoji[0].end, emoji[1].end, emoji[2].end), (1.0, 2.0, 3.0));
        let devanagari_line = "क\u{0947}ख";
        let devanagari = Lyrics::spread(devanagari_line, 0.0, 2.0);
        assert_eq!(
            devanagari
                .iter()
                .map(|w| w.text(devanagari_line))
                .collect::<Vec<_>>(),
            ["क\u{0947}", "ख"]
        );
    }

    #[test]
    fn picks_one_run_skipping_breaks_and_times_clip_and_spread() {
        let shared = Lyrics {
            ends: vec![11.0, 13.0, 15.0, 17.0, 19.0, 21.0, 23.0, 0.0],
            ..timed_lines(
                &["a", "b", "c", "♪", "d", "e", "f", "g"],
                &[10.0, 12.0, 14.0, 16.0, 18.0, 20.0, 22.0, 24.0],
                Vec::new(),
            )
        };
        assert_eq!(shared.pickable(), [0, 1, 2, 4, 5, 6, 7]);
        assert_eq!(shared.pick_start(None), Some(0));
        assert_eq!(shared.pick_start(Some(3)), Some(4));
        assert_eq!(shared.pick_start(Some(9)), Some(7));
        assert_eq!(Lyrics::plain("♪", String::new()).pick_start(Some(0)), None);

        assert_eq!(shared.picking(3, 2..=2), 2..=2, "a break is never picked");
        assert_eq!(shared.picking(4, 2..=2), 2..=4, "joins across the break");
        assert_eq!(shared.picking(2, 2..=4), 4..=4, "an end drops off");
        assert_eq!(shared.picking(4, 2..=4), 2..=2);
        assert_eq!(shared.picking(1, 2..=4), 1..=4);
        assert_eq!(
            shared.picking(6, 0..=5),
            1..=6,
            "the break doesn't count towards five"
        );
        assert_eq!(shared.picking(0, 1..=7), 0..=5);
        assert_eq!(shared.picking(7, 0..=1), 7..=7, "any other starts afresh");
        assert_eq!(shared.picking(1, 0..=2), 1..=1, "inside the run too");
        assert_eq!(shared.picking(0, 0..=0), 0..=0);

        assert_eq!(shared.clip(0..=2), Some(9.5..16.5));
        assert_eq!(
            shared.clip(3..=3),
            None,
            "a break alone has nothing to sing"
        );
        assert_eq!(Lyrics::plain("a", String::new()).clip(0..=0), None);
        let first = timed_lines(&["a"], &[0.25], Vec::new());
        assert_eq!(first.clip(0..=0), Some(0.0..6.75));
        let long = timed_lines(&["a", "b"], &[0.0, 100.0], Vec::new());
        assert_eq!(long.clip(0..=1), Some(0.0..30.0));
        let worded = Lyrics {
            ends: vec![9.0],
            ..timed_lines(
                &["a b"],
                &[5.0],
                vec![vec![
                    Word {
                        byte_start: 0,
                        byte_end: 2,
                        start: 5.0,
                        end: 6.0,
                    },
                    Word {
                        byte_start: 2,
                        byte_end: 3,
                        start: 6.0,
                        end: 7.0,
                    },
                ]],
            )
        };
        assert_eq!(worded.clip(0..=0), Some(4.5..8.5));

        let spread = Lyrics::spread("ab cd", 10.0, 15.0);
        assert_eq!(
            spread,
            [
                Word {
                    byte_start: 0,
                    byte_end: 3,
                    start: 10.0,
                    end: 13.0,
                },
                Word {
                    byte_start: 3,
                    byte_end: 5,
                    start: 13.0,
                    end: 15.0,
                },
            ]
        );
        let cjk = Lyrics::spread("歌う", 0.0, 2.0);
        assert_eq!(
            cjk,
            [
                Word {
                    byte_start: 0,
                    byte_end: 3,
                    start: 0.0,
                    end: 1.0,
                },
                Word {
                    byte_start: 3,
                    byte_end: 6,
                    start: 1.0,
                    end: 2.0,
                },
            ]
        );
        assert_eq!(shared.timed_words(7).last().map(|w| w.end), Some(29.0));
        assert_eq!(
            shared.timed_words(0),
            [Word {
                byte_start: 0,
                byte_end: 1,
                start: 10.0,
                end: 11.0,
            }]
        );
    }

    #[tokio::test]
    async fn slow_hub_hedges_with_lrc_red_and_respects_excluding() {
        let track = Track {
            id: "dQw4w9WgXcQ".into(),
            title: "Alpha".into(),
            artists: vec![crate::api::ArtistRef {
                id: None,
                name: "Beta".into(),
            }],
            duration: Some(200),
            ..Track::default()
        };
        let lines = lyrics(&[1.0, 3.0], false, sites::LRC_RED);
        let words = lyrics(&[1.0, 3.0], true, "Source: Better Lyrics");
        let none = HashSet::new();

        // Hub waits on a signal that lrc.red started, proving the hedge fired early.
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let lines_clone = lines.clone();
        let (found, lrc) = tokio::time::timeout(
            Duration::from_secs(5),
            other_sites_with(
                &track,
                &none,
                Duration::from_millis(10),
                || async move {
                    let _ = rx.await;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    Some(hub::Found::default())
                },
                || async move {
                    let _ = tx.send(());
                    Some(Some(lines_clone))
                },
            ),
        )
        .await
        .unwrap();
        assert!(found.asked_lrc_red);
        assert_eq!(lrc, Some(Some(lines.clone())));

        // Word-synced hub finishing before slow hedge cancels lrc.red cleanly.
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let words_clone = words.clone();
        let (found, lrc) = tokio::time::timeout(
            Duration::from_secs(5),
            other_sites_with(
                &track,
                &none,
                Duration::from_millis(10),
                || async move {
                    let _ = rx.await;
                    Some(hub::Found {
                        apple: vec![words_clone],
                        ..hub::Found::default()
                    })
                },
                || async move {
                    let _ = tx.send(());
                    std::future::pending::<Option<Option<Lyrics>>>().await
                },
            ),
        )
        .await
        .unwrap();
        assert_eq!(found.apple, std::slice::from_ref(&words));
        assert!(!found.asked_lrc_red);
        assert_eq!(lrc, Some(None));

        // A failed 1.5s hedge must not spoil `early_lrc_red.is_some()` when the hub wins with words.
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let words_clone = words.clone();
        let (found, lrc) = tokio::time::timeout(
            Duration::from_secs(5),
            other_sites_with(
                &track,
                &none,
                Duration::from_millis(10),
                || async move {
                    let _ = rx.await;
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    Some(hub::Found {
                        apple: vec![words_clone],
                        answered: true,
                        ..hub::Found::default()
                    })
                },
                || async move {
                    let _ = tx.send(());
                    None
                },
            ),
        )
        .await
        .unwrap();
        assert_eq!(found.apple, std::slice::from_ref(&words));
        assert!(!found.asked_lrc_red);
        assert_eq!(lrc, Some(None), "failed hedge keeps whole = true");

        // Excluding any source marks `find_excluding` as not `whole`.
        let video = Track {
            video: true,
            ..track.clone()
        };
        let excl = HashSet::from([Source::YouTube]);
        let res = find_excluding(&video, async { Ok(Some(lines.clone())) }, &excl)
            .await
            .unwrap();
        assert!(res.lyrics.is_empty());
        assert!(!res.whole, "excluded source never overwrites whole cache");

        // Hedge answering before word-synced hub keeps its answer and marks asked_lrc_red.
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let (words_clone, lines_clone) = (words.clone(), lines.clone());
        let (found, lrc) = tokio::time::timeout(
            Duration::from_secs(5),
            other_sites_with(
                &track,
                &none,
                Duration::from_millis(10),
                || async move {
                    let _ = rx.await;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    Some(hub::Found {
                        apple: vec![words_clone],
                        ..hub::Found::default()
                    })
                },
                || async move {
                    let _ = tx.send(());
                    Some(Some(lines_clone))
                },
            ),
        )
        .await
        .unwrap();
        assert_eq!(found.apple, [words]);
        assert!(found.asked_lrc_red);
        assert_eq!(lrc, Some(Some(lines.clone())));

        // Hub returning None immediately asks lrc.red without waiting out the hedge delay.
        let lines_clone = lines.clone();
        let (found, lrc) = tokio::time::timeout(
            Duration::from_secs(5),
            other_sites_with(
                &track,
                &none,
                Duration::from_secs(60),
                || async { None },
                || async move { Some(Some(lines_clone)) },
            ),
        )
        .await
        .unwrap();
        assert!(found.asked_lrc_red);
        assert_eq!(lrc, Some(Some(lines)));

        // Excluded lrc.red is never asked even when the hub is slow.
        let wrong = HashSet::from([Source::LrcRed]);
        let (found, lrc) = tokio::time::timeout(
            Duration::from_secs(5),
            other_sites_with(
                &track,
                &wrong,
                Duration::from_millis(10),
                || async {
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    Some(hub::Found::default())
                },
                || async {
                    panic!("excluded lrc.red was asked");
                },
            ),
        )
        .await
        .unwrap();
        assert!(found.asked_lrc_red);
        assert_eq!(lrc, Some(None));
    }

    #[test]
    fn hubs_binimum_counts_as_lrc_red_only_where_searched_alike() {
        let track = |title: &str, artists: &[&str]| Track {
            title: title.into(),
            artists: artists
                .iter()
                .map(|&name| crate::api::ArtistRef {
                    id: None,
                    name: name.into(),
                })
                .collect(),
            ..Track::default()
        };
        let heard = || hub::Found {
            asked_lrc_red: true,
            ..hub::Found::default()
        };
        let ask = |mut found: hub::Found, track: &Track| {
            let now = asks_lrc_red_now(&mut found, track);
            (now, found.asked_lrc_red)
        };
        let plain = track("Alpha", &["Beta"]);
        assert_eq!(ask(heard(), &plain), (false, true));
        assert_eq!(
            ask(hub::Found::default(), &plain),
            (true, false),
            "lrc.red never answered"
        );
        for (title, artists, why) in [
            (
                "Alpha (feat. Gamma)",
                &["Beta"][..],
                "searched without the credit",
            ),
            ("Alpha", &["Beta", "Gamma"], "searched by the first artist"),
            ("晴天", &["周杰倫"], "searched again in Simplified"),
            ("Alpha", &["Beta - Topic"], "searched without \" - Topic\""),
        ] {
            assert_eq!(ask(heard(), &track(title, artists)), (true, false), "{why}");
        }
        assert_eq!(
            ask(heard(), &track("ハレ晴レ", &["周杰倫"])),
            (false, true),
            "kana, so not simplified"
        );
        // Word timing YouTube's may yet reject leaves lrc.red to `find`.
        let words = hub::Found {
            apple: vec![lyrics(&[1.0, 3.0], true, "Source: Better Lyrics")],
            ..heard()
        };
        assert_eq!(
            ask(words, &track("Alpha", &["Beta", "Gamma"])),
            (false, false)
        );
    }

    #[tokio::test]
    async fn with_known_duration_and_existing_youtube_reuse() {
        let bare = Track {
            id: "vid12345678".into(),
            title: "Song".into(),
            ..Track::default()
        };
        assert_eq!(
            with_known_duration(bare.clone(), Some(184.6)).duration,
            Some(185)
        );
        assert_eq!(with_known_duration(bare.clone(), Some(0.0)).duration, None);
        assert_eq!(
            with_known_duration(bare.clone(), Some(f64::NAN)).duration,
            None
        );
        let kept = Track {
            duration: Some(210),
            ..bare.clone()
        };
        assert_eq!(with_known_duration(kept, Some(185.0)).duration, Some(210));

        // video with existing YouTube lyrics skips calling own and captions completely
        let video = Track {
            video: true,
            ..bare
        };
        let cached = lyrics(&[1.0, 3.0], false, "Source: YouTube");
        let found = find_with_existing(
            &video,
            async { panic!("existing YouTube lyrics should skip own fetch") },
            || async { panic!("existing YouTube lyrics should skip captions fetch") },
            vec![cached.clone()],
            &HashSet::new(),
        )
        .await
        .unwrap();
        assert_eq!(found.lyrics, [cached]);
        assert!(found.whole);
        assert!(!found.provisional);
    }

    #[test]
    fn netease_and_captions_sources_and_refills_limits_and_json() {
        assert_eq!(
            Source::of(&lyrics(&[], false, "Source: NetEase Cloud Music")),
            Some(Source::NetEase)
        );
        assert_eq!(
            Source::of(&lyrics(&[], false, "Source: YouTube captions")),
            Some(Source::Captions)
        );
        assert_eq!(Source::NetEase.name(), "NetEase Cloud Music");
        assert_eq!(Source::Captions.name(), "YouTube captions");
        assert_eq!(
            serde_json::to_string(&Source::NetEase).unwrap(),
            r#""netease""#
        );
        assert_eq!(
            serde_json::from_str::<Source>(r#""netease""#).unwrap(),
            Source::NetEase
        );
        assert_eq!(
            serde_json::to_string(&Source::Captions).unwrap(),
            r#""captions""#
        );
        assert_eq!(
            serde_json::from_str::<Source>(r#""captions""#).unwrap(),
            Source::Captions
        );

        // default lyrics omit refills and filled from serialised json
        let plain = lyrics(&[], false, "Source: YouTube");
        let plain_json = serde_json::to_string(&plain).unwrap();
        assert!(!plain_json.contains("refills"));
        assert!(!plain_json.contains("filled"));

        let filled = Lyrics {
            refills: BTreeMap::from([(0, "A**ha".into())]),
            filled: true,
            ..plain.clone()
        };
        let filled_json = serde_json::to_string(&filled).unwrap();
        assert!(filled_json.contains(r#""refills":{"0":"A**ha"}"#));
        assert!(filled_json.contains(r#""filled":true"#));
        assert_eq!(
            serde_json::from_str::<Lyrics>(&filled_json).unwrap(),
            filled
        );

        // refills must point at real lines and stay within u16::MAX bytes per line
        let max_alt = "a".repeat(usize::from(u16::MAX));
        let ok = Lyrics {
            refills: BTreeMap::from([(0, max_alt), (1, "ok".into())]),
            ..plain.clone()
        };
        assert!(ok.within_limits());

        let out_of_range = Lyrics {
            refills: BTreeMap::from([(2, "nope".into())]),
            ..plain.clone()
        };
        assert!(!out_of_range.within_limits());

        let empty_lines_with_refill = Lyrics {
            refills: BTreeMap::from([(0, "nope".into())]),
            ..Lyrics::default()
        };
        assert!(!empty_lines_with_refill.within_limits());

        let too_long = Lyrics {
            refills: BTreeMap::from([(0, "a".repeat(usize::from(u16::MAX) + 1))]),
            ..plain
        };
        assert!(!too_long.within_limits());
    }

    fn hub_answered(apple: Vec<Lyrics>, others: Vec<Lyrics>) -> hub::Found {
        hub::Found {
            apple,
            others,
            answered: true,
            ..hub::Found::default()
        }
    }

    #[tokio::test]
    async fn wave_two_asks_netease_only_when_unsynced_and_not_skipped() {
        let plain_own = lyrics(&[], false, "Source: YouTube");
        let synced_own = lyrics(&[1.0, 3.0], false, "Source: YouTube");
        let netease_synced = lyrics(&[1.1, 3.1], false, sites::NETEASE);
        let netease_wrong_song = Lyrics {
            lines: vec!["Gamma".into(), "Delta".into()],
            ..netease_synced.clone()
        };
        let none = HashSet::new();

        // plain YouTube lyrics with no synced wave-1 hits asks NetEase and picks it
        let (existing, skip) = split_existing(Vec::new(), &none);
        let ne = netease_synced.clone();
        let found = find_song(
            async { Ok(Some(plain_own.clone())) },
            || async { panic!("captions should not run when lyrics were found") },
            existing,
            &skip,
            &none,
            Sites {
                other: async { (hub_answered(Vec::new(), Vec::new()), Some(None)) },
                kugou: || async { Some(None) },
                lrclib: || async { Some(None) },
                lrc_red: || async { Some(None) },
                netease: || async move { Some(Some(ne)) },
                held_since: |_, _| false,
                kugou_as_given: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(found.lyrics, [netease_synced.clone(), plain_own.clone()]);
        assert!(found.whole);
        assert!(!found.provisional);

        // synced YouTube lyrics skip NetEase completely
        let (existing, skip) = split_existing(Vec::new(), &none);
        let found = find_song(
            async { Ok(Some(synced_own.clone())) },
            || async { panic!("captions should not run") },
            existing,
            &skip,
            &none,
            Sites {
                other: async { (hub_answered(Vec::new(), Vec::new()), Some(None)) },
                kugou: || async { Some(None) },
                lrclib: || async { panic!("lrclib should not run when synced") },
                lrc_red: || async { Some(None) },
                netease: || async { panic!("netease should not run when synced") },
                held_since: |_, _| false,
                kugou_as_given: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(found.lyrics, [synced_own]);
        assert!(found.whole);

        // excluded NetEase is never queried and marks the result partial
        let excl = HashSet::from([Source::NetEase]);
        let (existing, skip) = split_existing(Vec::new(), &excl);
        let found = find_song(
            async { Ok(Some(plain_own.clone())) },
            || async { panic!("captions should not run") },
            existing,
            &skip,
            &excl,
            Sites {
                other: async { (hub_answered(Vec::new(), Vec::new()), Some(None)) },
                kugou: || async { Some(None) },
                lrclib: || async { Some(None) },
                lrc_red: || async { Some(None) },
                netease: || async { panic!("excluded netease should not run") },
                held_since: |_, _| false,
                kugou_as_given: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(found.lyrics, std::slice::from_ref(&plain_own));
        assert!(!found.whole);

        // cached NetEase in existing skips refetching and feeds into the choice
        let (existing, skip) = split_existing(vec![netease_synced.clone()], &none);
        let found = find_song(
            async { Ok(Some(plain_own.clone())) },
            || async { panic!("captions should not run") },
            existing,
            &skip,
            &none,
            Sites {
                other: async { (hub_answered(Vec::new(), Vec::new()), Some(None)) },
                kugou: || async { Some(None) },
                lrclib: || async { panic!("lrclib should not run when cached netease is synced") },
                lrc_red: || async { Some(None) },
                netease: || async { panic!("cached netease should not run again") },
                held_since: |_, _| false,
                kugou_as_given: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(found.lyrics, [netease_synced, plain_own.clone()]);
        assert!(found.whole);

        // a NetEase timeout/failure leaves whole = false
        let (existing, skip) = split_existing(Vec::new(), &none);
        let found = find_song(
            async { Ok(Some(plain_own.clone())) },
            || async { panic!("captions should not run") },
            existing,
            &skip,
            &none,
            Sites {
                other: async { (hub_answered(Vec::new(), Vec::new()), Some(None)) },
                kugou: || async { Some(None) },
                lrclib: || async { Some(None) },
                lrc_red: || async { Some(None) },
                netease: || async { None },
                held_since: |_, _| false,
                kugou_as_given: true,
            },
        )
        .await
        .unwrap();
        assert!(!found.whole);

        // disagreeing NetEase lyrics are rejected against YouTube's
        let (existing, skip) = split_existing(Vec::new(), &none);
        let found = find_song(
            async { Ok(Some(plain_own.clone())) },
            || async { panic!("captions should not run") },
            existing,
            &skip,
            &none,
            Sites {
                other: async { (hub_answered(Vec::new(), Vec::new()), Some(None)) },
                kugou: || async { Some(None) },
                lrclib: || async { Some(None) },
                lrc_red: || async { Some(None) },
                netease: || async move { Some(Some(netease_wrong_song)) },
                held_since: |_, _| false,
                kugou_as_given: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(found.lyrics, [plain_own]);
        assert!(found.whole);
    }

    #[tokio::test]
    async fn uncensors_agreeing_sources_across_the_pipeline() {
        let rest = [
            "Never gonna stop it now",
            "Running through the night again",
            "Holding on until the end",
        ];
        let mut censored_lines = vec!["What the **** is this".to_owned()];
        censored_lines.extend(rest.into_iter().map(str::to_owned));
        let mut donor_lines = vec!["What the hell is this".to_owned()];
        donor_lines.extend(rest.into_iter().map(str::to_owned));

        let apple_censored = Lyrics {
            lines: censored_lines,
            starts: vec![1.0, 4.0, 7.0, 10.0],
            words: vec![
                Lyrics::spread("What the **** is this", 1.0, 3.0),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ],
            source: sites::LRC_RED.into(),
            ..Lyrics::default()
        };
        let own_uncensored = Lyrics {
            lines: donor_lines,
            starts: vec![1.0, 4.0, 7.0, 10.0],
            source: "Source: YouTube".into(),
            ..Lyrics::default()
        };
        let none = HashSet::new();
        let (existing, skip) = split_existing(Vec::new(), &none);
        let found = find_song(
            async { Ok(Some(own_uncensored)) },
            || async { panic!("captions should not run") },
            existing,
            &skip,
            &none,
            Sites {
                other: async { (hub_answered(vec![apple_censored], Vec::new()), Some(None)) },
                kugou: || async { panic!("kugou should not run with word timing") },
                lrclib: || async { panic!("lrclib should not run when synced") },
                lrc_red: || async { panic!("lrc.red should not run with word timing") },
                netease: || async { panic!("netease should not run when synced") },
                held_since: |_, _| false,
                kugou_as_given: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(found.lyrics[0].source, sites::LRC_RED);
        assert_eq!(found.lyrics[0].lines[0], "What the hell is this");
        assert!(found.lyrics[0].filled);
        assert_eq!(
            found.lyrics[0].refills.get(&0).map(String::as_str),
            Some("What the **** is this")
        );
        assert!(found.lyrics[0].is_word_synced());
    }

    #[tokio::test]
    async fn captions_fallback_works_for_videos_and_songs_and_respects_exclusions() {
        let video = Track {
            id: "dQw4w9WgXcQ".into(),
            title: "Song".into(),
            video: true,
            ..Track::default()
        };
        let cap = lyrics(&[1.0, 3.0], false, captions::CAPTIONS);
        let none = HashSet::new();

        // music video without YouTube lyrics falls back to captions
        let cap_clone = cap.clone();
        let found = find_with_existing(
            &video,
            async { Ok(None) },
            || async move { Some(Some(cap_clone)) },
            Vec::new(),
            &none,
        )
        .await
        .unwrap();
        assert_eq!(found.lyrics, std::slice::from_ref(&cap));
        assert!(found.whole);
        assert!(!found.provisional);

        // a failed captions request is never kept
        let found = find_with_existing(
            &video,
            async { Ok(None) },
            || async { None },
            Vec::new(),
            &none,
        )
        .await
        .unwrap();
        assert!(found.lyrics.is_empty());
        assert!(!found.whole);
        assert!(found.provisional);

        // nor for a song whose sites all came up empty
        let (existing, skip) = split_existing(Vec::new(), &none);
        let found = find_song(
            async { Ok(None) },
            || async { None },
            existing,
            &skip,
            &none,
            Sites {
                other: async { (hub_answered(Vec::new(), Vec::new()), Some(None)) },
                kugou: || async { Some(None) },
                lrclib: || async { Some(None) },
                lrc_red: || async { Some(None) },
                netease: || async { Some(None) },
                held_since: |_, _| false,
                kugou_as_given: true,
            },
        )
        .await
        .unwrap();
        assert!(found.lyrics.is_empty());
        assert!(!found.whole);
        assert!(found.provisional);

        // music video with cached captions reuses them without calling the closure
        let found = find_with_existing(
            &video,
            async { Ok(None) },
            || async { panic!("cached captions should skip fetch") },
            vec![cap.clone()],
            &none,
        )
        .await
        .unwrap();
        assert_eq!(found.lyrics, std::slice::from_ref(&cap));
        assert!(found.whole);

        // music video falls back to captions when YouTube was reported wrong
        let excl_yt = HashSet::from([Source::YouTube]);
        let cap_clone = cap.clone();
        let found = find_with_existing(
            &video,
            async { Ok(Some(lyrics(&[1.0, 3.0], false, "Source: YouTube"))) },
            || async move { Some(Some(cap_clone)) },
            Vec::new(),
            &excl_yt,
        )
        .await
        .unwrap();
        assert_eq!(found.lyrics, std::slice::from_ref(&cap));
        assert!(!found.whole);
        assert!(!found.provisional);

        // over-limit captions get dropped instead of entering Found
        let huge_cap = Lyrics {
            lines: vec!["x".into(); formats::MAX_LINES + 1],
            starts: vec![1.0; formats::MAX_LINES + 1],
            source: captions::CAPTIONS.into(),
            ..Lyrics::default()
        };
        let found = find_with_existing(
            &video,
            async { Ok(None) },
            || async move { Some(Some(huge_cap)) },
            Vec::new(),
            &none,
        )
        .await
        .unwrap();
        assert!(found.lyrics.is_empty());

        // music video skips captions completely when Source::Captions is excluded
        let excl_cap = HashSet::from([Source::Captions]);
        let found = find_with_existing(
            &video,
            async { Ok(None) },
            || async { panic!("excluded captions should not run") },
            vec![cap.clone()],
            &excl_cap,
        )
        .await
        .unwrap();
        assert!(found.lyrics.is_empty());
        assert!(!found.whole);
        assert!(!found.provisional);

        // non-video falls back to captions only when every real source comes up empty
        let (existing, skip) = split_existing(Vec::new(), &none);
        let cap_clone = cap.clone();
        let found = find_song(
            async { Ok(None) },
            || async move { Some(Some(cap_clone)) },
            existing,
            &skip,
            &none,
            Sites {
                other: async { (hub_answered(Vec::new(), Vec::new()), Some(None)) },
                kugou: || async { panic!("kugou needs YouTube reference") },
                lrclib: || async { Some(None) },
                lrc_red: || async { panic!("lrc.red needs YouTube reference") },
                netease: || async { Some(None) },
                held_since: |_, _| false,
                kugou_as_given: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(found.lyrics, std::slice::from_ref(&cap));
        assert!(found.whole);

        // non-video skips captions when excluded
        let (existing, skip) = split_existing(Vec::new(), &excl_cap);
        let found = find_song(
            async { Ok(None) },
            || async { panic!("excluded captions should not run") },
            existing,
            &skip,
            &excl_cap,
            Sites {
                other: async { (hub_answered(Vec::new(), Vec::new()), Some(None)) },
                kugou: || async { Some(None) },
                lrclib: || async { Some(None) },
                lrc_red: || async { Some(None) },
                netease: || async { Some(None) },
                held_since: |_, _| false,
                kugou_as_given: true,
            },
        )
        .await
        .unwrap();
        assert!(found.lyrics.is_empty());
        assert!(!found.whole);

        // cached captions do not block wave-2 real sources and get dropped once real lyrics arrive
        let real = lyrics(&[1.0, 3.0], false, sites::NETEASE);
        let (existing, skip) = split_existing(vec![cap.clone()], &none);
        let real_clone = real.clone();
        let found = find_song(
            async { Ok(None) },
            || async { panic!("captions should not run when real lyrics arrive") },
            existing,
            &skip,
            &none,
            Sites {
                other: async { (hub_answered(Vec::new(), Vec::new()), Some(None)) },
                kugou: || async { Some(None) },
                lrclib: || async { Some(None) },
                lrc_red: || async { Some(None) },
                netease: || async move { Some(Some(real_clone)) },
                held_since: |_, _| false,
                kugou_as_given: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(found.lyrics, [real]);

        // cached captions are reused without refetching if real sources still come up empty
        let (existing, skip) = split_existing(vec![cap.clone()], &none);
        let found = find_song(
            async { Ok(None) },
            || async { panic!("cached captions should skip refetch") },
            existing,
            &skip,
            &none,
            Sites {
                other: async { (hub_answered(Vec::new(), Vec::new()), Some(None)) },
                kugou: || async { Some(None) },
                lrclib: || async { Some(None) },
                lrc_red: || async { Some(None) },
                netease: || async { Some(None) },
                held_since: |_, _| false,
                kugou_as_given: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(found.lyrics, [cap]);
    }

    #[tokio::test]
    async fn provisional_flag_tracks_unanswered_held_sources_and_stays_false_for_videos() {
        let none = HashSet::new();

        // when every asked source answered, an unrelated held host never marks provisional
        let (existing, skip) = split_existing(Vec::new(), &none);
        let complete = find_song(
            async { Ok(Some(lyrics(&[1.0, 3.0], false, "Source: YouTube"))) },
            || async { panic!("captions should not run") },
            existing,
            &skip,
            &none,
            Sites {
                other: async { (hub_answered(Vec::new(), Vec::new()), Some(None)) },
                kugou: || async { Some(None) },
                lrclib: || async { panic!("lrclib skipped when synced") },
                lrc_red: || async { Some(None) },
                netease: || async { panic!("netease skipped when synced") },
                held_since: |_, _| true,
                kugou_as_given: true,
            },
        )
        .await
        .unwrap();
        assert!(complete.whole);
        assert!(!complete.provisional);

        // an unanswered source whose host is held marks provisional
        let (existing, skip) = split_existing(Vec::new(), &none);
        let netease_held = find_song(
            async { Ok(Some(lyrics(&[], false, "Source: YouTube"))) },
            || async { panic!("captions should not run") },
            existing,
            &skip,
            &none,
            Sites {
                other: async { (hub_answered(Vec::new(), Vec::new()), Some(None)) },
                kugou: || async { Some(None) },
                lrclib: || async { Some(None) },
                lrc_red: || async { Some(None) },
                netease: || async { None },
                held_since: |host, _| host == sites::NETEASE_HOST,
                kugou_as_given: true,
            },
        )
        .await
        .unwrap();
        assert!(!netease_held.whole);
        assert!(netease_held.provisional);

        // an unanswered source stays non-provisional if only a different host is held
        let (existing, skip) = split_existing(Vec::new(), &none);
        let other_held = find_song(
            async { Ok(Some(lyrics(&[], false, "Source: YouTube"))) },
            || async { panic!("captions should not run") },
            existing,
            &skip,
            &none,
            Sites {
                other: async { (hub_answered(Vec::new(), Vec::new()), Some(None)) },
                kugou: || async { Some(None) },
                lrclib: || async { Some(None) },
                lrc_red: || async { Some(None) },
                netease: || async { None },
                held_since: |host, _| host == sites::KUGOU_SEARCH_HOST,
                kugou_as_given: true,
            },
        )
        .await
        .unwrap();
        assert!(!other_held.whole);
        assert!(!other_held.provisional);

        // unanswered hub while hub is held or missed renewal marks provisional
        let (existing, skip) = split_existing(Vec::new(), &none);
        let hub_held = find_song(
            async { Ok(Some(lyrics(&[1.0, 3.0], false, "Source: YouTube"))) },
            || async { panic!("captions should not run") },
            existing,
            &skip,
            &none,
            Sites {
                other: async { (hub::Found::default(), Some(None)) },
                kugou: || async { Some(None) },
                lrclib: || async { panic!("lrclib skipped when synced") },
                lrc_red: || async { Some(None) },
                netease: || async { panic!("netease skipped when synced") },
                held_since: |host, _| host == hub::HOST,
                kugou_as_given: true,
            },
        )
        .await
        .unwrap();
        assert!(!hub_held.whole);
        assert!(hub_held.provisional);

        let video = Track {
            id: "dQw4w9WgXcQ".into(),
            title: "Song".into(),
            video: true,
            ..Track::default()
        };
        let found = find_with_existing(
            &video,
            async { Ok(Some(lyrics(&[1.0, 3.0], false, "Source: YouTube"))) },
            || async { panic!("captions should not run") },
            Vec::new(),
            &none,
        )
        .await
        .unwrap();
        assert!(!found.provisional);
    }

    #[tokio::test]
    async fn skips_kugou_after_a_clean_hub_miss_and_lets_off_its_failure_unless_held() {
        let none = HashSet::new();
        let synced_own = lyrics(&[1.0, 3.0], false, "Source: YouTube");

        // Clean hub KuGou miss skips direct KuGou when title/artist match what the hub sent.
        let (existing, skip) = split_existing(Vec::new(), &none);
        let mut hub_kugou_miss = hub_answered(Vec::new(), Vec::new());
        hub_kugou_miss.asked_kugou_miss = true;
        hub_kugou_miss.asked_lrc_red = true;
        let found = find_song(
            async { Ok(Some(synced_own.clone())) },
            || async { panic!("captions should not run") },
            existing,
            &skip,
            &none,
            Sites {
                other: async move { (hub_kugou_miss, Some(None)) },
                kugou: || async { panic!("direct kugou should be skipped after clean hub miss") },
                lrclib: || async { panic!("lrclib skipped when synced") },
                lrc_red: || async { panic!("lrc.red already asked by hub") },
                netease: || async { panic!("netease skipped when synced") },
                held_since: |_, _| false,
                kugou_as_given: true,
            },
        )
        .await
        .unwrap();
        assert!(found.whole);

        // KuGou timing out after the hub answered keeps `whole`, so replays don't refetch the hub.
        let (existing, skip) = split_existing(Vec::new(), &none);
        let found = find_song(
            async { Ok(Some(synced_own.clone())) },
            || async { panic!("captions should not run") },
            existing,
            &skip,
            &none,
            Sites {
                other: async { (hub_answered(Vec::new(), Vec::new()), Some(None)) },
                kugou: || async { None },
                lrclib: || async { panic!("lrclib skipped when synced") },
                lrc_red: || async { Some(None) },
                netease: || async { panic!("netease skipped when synced") },
                held_since: |_, _| false,
                kugou_as_given: true,
            },
        )
        .await
        .unwrap();
        assert!(found.whole);
        assert!(!found.provisional);

        // but KuGou on hold leaves the answer provisional rather than kept whole
        let (existing, skip) = split_existing(Vec::new(), &none);
        let found = find_song(
            async { Ok(Some(synced_own)) },
            || async { panic!("captions should not run") },
            existing,
            &skip,
            &none,
            Sites {
                other: async { (hub_answered(Vec::new(), Vec::new()), Some(None)) },
                kugou: || async { None },
                lrclib: || async { panic!("lrclib skipped when synced") },
                lrc_red: || async { Some(None) },
                netease: || async { panic!("netease skipped when synced") },
                held_since: |host, _| host == sites::KUGOU_LYRIC_HOST,
                kugou_as_given: true,
            },
        )
        .await
        .unwrap();
        assert!(!found.whole);
        assert!(found.provisional);
    }
}
