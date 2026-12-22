//! Whether another site's song and lyrics are the ones YouTube is playing.

use std::{borrow::Cow, collections::HashMap};

use icu_normalizer::{
    ComposingNormalizerBorrowed, DecomposingNormalizerBorrowed,
    properties::CanonicalCombiningClassMapBorrowed,
};
#[cfg(windows)]
use windows_sys::Win32::Globalization::LCMAP_SIMPLIFIED_CHINESE;

/// Asking for Simplified Chinese characters. Off Windows nothing simplifies
/// them, so the flag only names the intent and the common characters below
/// still fold.
#[cfg(not(windows))]
const LCMAP_SIMPLIFIED_CHINESE: u32 = 0;

use super::{Lyrics, Word};
use crate::api::{Track, convert::map_string};

const BARE_CREDITS: [&str; 5] = ["feat", "feat.", "ft", "ft.", "featuring"];
const PACKAGING: [&str; 14] = [
    "",
    "video",
    "audio",
    "lyric",
    "lyrics",
    "lyricvideo",
    "lyricsvideo",
    "visualiser",
    "visualizer",
    "mv",
    "hd",
    "hq",
    "4k",
    "fullsong",
];
const VERSION_WORDS: [&str; 19] = [
    "live",
    "remix",
    "mix",
    "acoustic",
    "sped",
    "slowed",
    "nightcore",
    "instrumental",
    "karaoke",
    "demo",
    "edit",
    "extended",
    "drumless",
    "reprise",
    "unplugged",
    "version",
    "cover",
    "orchestral",
    "rework",
];
/// Words that set a recording apart though its lyrics match, which only
/// callers matching audio tell apart.
const EDITION_WORDS: [&str; 8] = [
    "8d",
    "clean",
    "acapella",
    "acappella",
    "capella",
    "cappella",
    "recorded",
    "dub",
];
/// The bits of `parts`' versions that lyrics tell apart.
const LYRIC_VERSIONS: u32 = (1 << VERSION_WORDS.len()) - 1;
const CREDIT_JOINS: [&str; 8] = [
    " and ",
    " x ",
    " with ",
    " feat. ",
    " feat ",
    " ft. ",
    " ft ",
    " featuring ",
];

/// The title as a lyrics site files it: without credits or upload labels, but
/// keeping a version such as "(Live)", lest another recording's lyrics be taken.
pub(crate) fn title(title: &str) -> String {
    tidy(title, &cut(title).0)
}

/// `kept`, as `cut` leaves `title`, in single spaces, or `title` should nothing be left.
fn tidy(title: &str, kept: &str) -> String {
    let mut name = String::with_capacity(kept.len());
    for word in kept.split_whitespace() {
        if !name.is_empty() {
            name.push(' ');
        }
        name.push_str(word);
    }
    let end = name
        .trim_end_matches(|c: char| c.is_whitespace() || ",-–—".contains(c))
        .len();
    name.truncate(end);
    if name.is_empty() {
        title.to_owned()
    } else {
        name
    }
}

/// The title without credits or labels, what a bare credit cut from a dash,
/// bar or slash on with any unbracketed text after it, and the credited names.
fn cut(title: &str) -> (String, String, String) {
    let (mut kept, mut tail, mut names) = (String::new(), String::new(), String::new());
    let mut credited = false;
    scan(title, |part, bracketed| {
        if bracketed {
            if let Some(credit) = credit_names(part) {
                // "(with Lyrics)" is a label, not a name.
                if !is_packaging(&key(credit)) {
                    names.push(',');
                    names.push_str(credit);
                }
            } else if !is_packaging(&key(part)) {
                kept.push_str(part);
            }
        } else if credited {
            tail.push_str(part);
        } else {
            // A bare credit runs to the next bracket. The title's first word is
            // a name, as in "Ft. Lauderdale".
            let at = |word: &str| word.as_ptr().addr() - part.as_ptr().addr();
            let skip = usize::from(kept.trim().is_empty());
            let mut words = part.split_whitespace().skip(skip);
            match words.find(|word| is_bare_credit(word)) {
                Some(credit) => {
                    kept.push_str(&part[..at(credit)]);
                    credited = true;
                    // A word opening with a dash ends the names, unlike the hyphen in "Jay-Z".
                    let end = match words.find(|w| w.starts_with(['-', '–', '—', '|', '/'])) {
                        Some(dash) => {
                            tail.push_str(&part[at(dash)..]);
                            at(dash)
                        }
                        None => part.len(),
                    };
                    names.push(',');
                    names.push_str(&part[at(credit) + credit.len()..end]);
                }
                None => kept.push_str(part),
            }
        }
    });
    (kept, tail, names)
}

/// A track's title as a song-version match compares it, taken apart in one pass.
pub(in crate::api) struct Recording {
    name: String,
    /// Every version and edition word, even those `title` cuts after a bare credit.
    versions: u32,
    /// What a bare credit cut past the names, as "Stripped" in "Song ft. X -
    /// Stripped", as a `key`; empty for a label such as "- Official Video".
    tail: String,
    /// The names the title credits.
    credits: Vec<String>,
    artists: Vec<String>,
}

impl Recording {
    pub(in crate::api) fn new(track: &Track) -> Self {
        let title = song_title(track);
        let (kept, tail, mut names) = cut(title);
        // The names a video's "A & B - " gave are credits too, so a solo song won't pass.
        names.push(',');
        names.push_str(&track.title[..title.as_ptr().addr() - track.title.as_ptr().addr()]);
        // Not a bracketed credit's words, as "Clean" in "(feat. Clean Bandit)"; a bare
        // credit runs on, so its words still count, lest it hide an "acapella".
        let mut versions = 0;
        scan(title, |part, bracketed| {
            if !bracketed || credit_names(part).is_none() {
                versions |= version_bits(part);
            }
        });
        let tail = key(&tail);
        Self {
            name: tidy(title, &kept).to_lowercase(),
            versions,
            tail: if is_packaging(&tail) {
                String::new()
            } else {
                tail
            },
            credits: credits(&names),
            artists: track
                .artists
                .iter()
                .flat_map(|a| credits(&a.name))
                .collect(),
        }
    }

    /// The same name, versions and tail, with every name either title credits
    /// also credited by the other track, in its title or artists.
    pub(in crate::api) fn same_as(&self, other: &Self) -> bool {
        let covered = |a: &Self, b: &Self| {
            (a.credits.iter()).all(|name| b.credits.contains(name) || b.artists.contains(name))
        };
        self.name == other.name
            && self.versions == other.versions
            && self.tail == other.tail
            && covered(self, other)
            && covered(other, self)
    }
}

/// The first artist's name left once YouTube's " - Topic" is cut.
pub(super) fn artist(track: &Track) -> Option<String> {
    track
        .artists
        .iter()
        .map(|a| without_topic(&a.name))
        .find(|name| !name.is_empty())
        .map(str::to_owned)
}

/// A track's normalised title, version bits, artist credits, and duration
/// precomputed once to compare against many search candidates.
pub(super) struct TrackMatch {
    name: String,
    versions: u32,
    artists: Vec<String>,
    duration: Option<u32>,
}

impl TrackMatch {
    pub(super) fn new(track: &Track) -> Self {
        let (name, versions) = parts(&track.title);
        let artists = track
            .artists
            .iter()
            .flat_map(|a| credits(&a.name))
            .collect();
        Self {
            name,
            versions,
            artists,
            duration: track.duration,
        }
    }

    /// The same name, the same version, a shared artist and within 3 s.
    pub(super) fn same_song(&self, title: &str, artist: &str, duration: Option<f64>) -> bool {
        close(self.duration, duration) && self.same_name(title, artist)
    }

    fn same_name(&self, title: &str, artist: &str) -> bool {
        same_title(&self.name, self.versions, title) && {
            let theirs = credits(artist);
            self.artists.iter().any(|name| theirs.contains(name))
        }
    }
}

/// The same name and version, checked before any credits are worked out.
fn same_title(name: &str, versions: u32, title: &str) -> bool {
    let (theirs, their_versions) = parts(title);
    name == theirs && (versions ^ their_versions) & LYRIC_VERSIONS == 0
}

/// Both lengths known and within 3 s.
fn close(ours: Option<u32>, theirs: Option<f64>) -> bool {
    matches!((ours, theirs), (Some(ours), Some(theirs)) if (f64::from(ours) - theirs).abs() <= 3.0)
}

/// The same name, the same version, a shared artist and within 3 s. Remasters
/// count as the same, as their words and timing are.
pub(crate) fn same_song(track: &Track, title: &str, artist: &str, duration: Option<f64>) -> bool {
    close(track.duration, duration) && same_name(track, title, artist)
}

/// `same_song` for a song without a length.
pub(in crate::api) fn same_name(track: &Track, title: &str, artist: &str) -> bool {
    let (ours, our_versions) = parts(&track.title);
    same_title(&ours, our_versions, title) && {
        let theirs = credits(artist);
        track
            .artists
            .iter()
            .any(|a| credits(&a.name).iter().any(|name| theirs.contains(name)))
    }
}

/// Every artist `artist` credits is among the song's.
pub(in crate::api) fn all_artists(track: &Track, artist: &str) -> bool {
    let ours: Vec<String> = track
        .artists
        .iter()
        .flat_map(|a| credits(&a.name))
        .collect();
    let theirs = credits(artist);
    !theirs.is_empty() && theirs.iter().all(|name| ours.contains(name))
}

/// Normalised work title with editions stripped, hoistable across loops.
pub(in crate::api) fn work_key(title: &str) -> String {
    parts(title).0
}

/// The same album name, editions aside.
pub(in crate::api) fn same_album(album: &str, other: &str) -> bool {
    work_key(album) == work_key(other)
}

/// Editions a playlist keeps apart though their lyrics match.
pub(in crate::api) fn same_edition(title: &str, other: &str) -> bool {
    (parts(title).1 ^ parts(other).1) & !LYRIC_VERSIONS == 0
}

/// A music video's title without a leading "Artist - " when that artist is credited.
pub(in crate::api) fn song_title(track: &Track) -> &str {
    if !track.video {
        return &track.title;
    }
    let Some((prefix, rest)) = [" - ", " – ", " — "]
        .into_iter()
        .find_map(|sep| track.title.split_once(sep))
    else {
        return &track.title;
    };
    let (lead, rest) = (credits(prefix), rest.trim());
    let credited = !rest.is_empty()
        && track
            .artists
            .iter()
            .any(|a| credits(&a.name).iter().any(|name| lead.contains(name)));
    if credited { rest } else { &track.title }
}

/// Bounds alignment memory against hostile or huge lyric submissions.
const MAX_TOKENS: usize = 6_000;

/// YouTube's lyrics tokenised once, to hold each site's against.
pub(super) struct Reference {
    tokens: Tokens,
    /// Each word's id, counting from 0, so `align`'s masks stay small.
    interned: HashMap<String, usize>,
}

impl Reference {
    pub(super) fn new(lyrics: &Lyrics) -> Self {
        let mut interned = HashMap::new();
        let tokens = tokens(lyrics, usize::MAX, |text| {
            if let Some(&id) = interned.get(text) {
                return id;
            }
            let id = interned.len();
            interned.insert(text.to_owned(), id);
            id
        });
        Self { tokens, interned }
    }

    /// Whether the candidate has mostly these words in their order and, when
    /// both are timed, starts its lines with these: a live take has the words
    /// but not the timing.
    pub(super) fn agrees(&self, candidate: &Lyrics) -> bool {
        let ours = &self.tokens;
        let count = ours.ids.len();
        if count == 0 || count > MAX_TOKENS {
            return false;
        }
        // A far longer answer is another text, and would only cost memory to
        // align. Its words ours lack share an id that matches nothing.
        let most = (4 * count + 64).min(MAX_TOKENS);
        let theirs = tokens(candidate, most, |text| {
            self.interned.get(text).copied().unwrap_or(usize::MAX)
        });
        if theirs.ids.len() > most {
            return false;
        }
        let needed = 0.6 * count as f64;
        // The words in common bound the match, sparing aligning another song.
        let mut left = vec![0usize; self.interned.len()];
        for &id in &theirs.ids {
            if let Some(n) = left.get_mut(id) {
                *n += 1;
            }
        }
        let mut shared = 0;
        for &id in &ours.ids {
            if left[id] > 0 {
                left[id] -= 1;
                shared += 1;
            }
        }
        if (shared as f64) < needed {
            return false;
        }
        if ours.starts.is_empty() || theirs.starts.is_empty() {
            return (align_len(&ours.ids, &theirs.ids) as f64) >= needed;
        }
        // How much later the candidate starts each line both start with the same word.
        let mut gaps = Vec::new();
        let (mut oi, mut ti) = (0usize, 0usize);
        let kept = align(&ours.ids, &theirs.ids, |i, j| {
            let (i, j) = (i as u32, j as u32);
            while oi < ours.starts.len() && ours.starts[oi].0 < i {
                oi += 1;
            }
            while ti < theirs.starts.len() && theirs.starts[ti].0 < j {
                ti += 1;
            }
            if oi < ours.starts.len()
                && ours.starts[oi].0 == i
                && ti < theirs.starts.len()
                && theirs.starts[ti].0 == j
            {
                gaps.push(theirs.starts[ti].1 - ours.starts[oi].1);
            }
        });
        if (kept as f64) < needed {
            return false;
        }
        if gaps.is_empty() {
            return true;
        }
        gaps.sort_unstable_by(f64::total_cmp);
        let middle = gaps.len() / 2;
        let median = if gaps.len().is_multiple_of(2) {
            (gaps[middle - 1] + gaps[middle]) / 2.0
        } else {
            gaps[middle]
        };
        median.abs() <= 1.5
    }
}

/// Traditional Chinese characters in their Simplified forms, which the Chinese
/// sites file names under.
pub(super) fn simplified(text: &str) -> Cow<'_, str> {
    if !text
        .chars()
        .any(|c| matches!(u32::from(c), 0x3400..0xA000 | 0x20000..))
    {
        return Cow::Borrowed(text);
    }
    let mut out: Vec<u16> = map_string(text, LCMAP_SIMPLIFIED_CHINESE, true);
    if out.is_empty() {
        return Cow::Borrowed(text);
    }
    // Windows leaves these common ones be, though their Simplified forms are
    // what the sites file names under.
    for unit in &mut out {
        *unit = match *unit {
            0x5F8C => 0x540E, // 後 to 后
            0x65BC => 0x4E8E, // 於 to 于
            0x9EBD => 0x4E48, // 麽, as Windows makes 麼, to 么
            unit => unit,
        };
    }
    String::from_utf16(&out).map_or(Cow::Borrowed(text), Cow::Owned)
}

/// Calls `body` with each stretch outside brackets and each bracketed group,
/// brackets included, in order.
fn scan<'a>(text: &'a str, mut body: impl FnMut(&'a str, bool)) {
    let mut rest = text;
    while let Some(open) = rest.find(['(', '['])
        && let Some(close) = rest[open + 1..].find([')', ']'])
    {
        let close = open + 1 + close;
        body(&rest[..open], false);
        body(&rest[open..=close], true);
        rest = &rest[close + 1..];
    }
    body(rest, false);
}

fn is_bare_credit(word: &str) -> bool {
    BARE_CREDITS
        .iter()
        .any(|credit| word.eq_ignore_ascii_case(credit))
}

/// The names in "(feat. X)", "[ft. X]" or "(with X)", or none for another group.
fn credit_names(group: &str) -> Option<&str> {
    let inside = group[1..group.len() - 1].trim_start();
    let first = &inside[..inside
        .find(|c: char| !c.is_alphabetic())
        .unwrap_or(inside.len())];
    (first.eq_ignore_ascii_case("with") || is_bare_credit(first)).then(|| &inside[first.len()..])
}

/// "(Official Music Video)", "[Lyrics]" and the like, as a `key`.
fn is_packaging(key: &str) -> bool {
    let mut label = key;
    for prefix in ["official", "music"] {
        label = label.strip_prefix(prefix).unwrap_or(label);
    }
    PACKAGING.contains(&label)
}

/// The name outside brackets and before any " - " suffix, and the version and
/// edition words in the rest, as bits of `VERSION_WORDS` then `EDITION_WORDS`.
pub(crate) fn parts(title: &str) -> (String, u32) {
    let kept = self::title(title);
    let (mut outside, mut rest) = (String::new(), String::new());
    scan(&kept, |part, bracketed| {
        if bracketed {
            outside.push(' ');
            rest.push_str(part);
        } else {
            outside.push_str(part);
        }
    });
    if let Some(dash) = outside.find(" - ") {
        rest.push_str(&outside[dash + 3..]);
        outside.truncate(dash);
    }
    let mut name = key(&outside);
    // A title of symbols keeps them, lest "✨" and "🪐" both have no name and
    // pass as one.
    if name.is_empty() {
        name = folded(&outside);
        name.retain(|c| !c.is_whitespace());
    }
    if name.is_empty() {
        name = key(&kept);
    }
    (name, version_bits(&rest))
}

/// The version and edition words in `text`, as bits of `VERSION_WORDS` then `EDITION_WORDS`.
fn version_bits(text: &str) -> u32 {
    words(&folded(text))
        .filter_map(|word| {
            (VERSION_WORDS.iter().chain(&EDITION_WORDS)).position(|&version| version == word)
        })
        .fold(0, |set, i| set | 1 << i)
}

pub(crate) fn without_topic(name: &str) -> &str {
    let trimmed = name.trim_end();
    trimmed.strip_suffix(" - Topic").unwrap_or(trimmed).trim()
}

/// Strips bracketed tags, bare featured credits, and trailing dash suffixes for version search.
pub(crate) fn bare_title(title: &str) -> String {
    let mut outside = String::with_capacity(title.len());
    let mut depth = 0u32;
    for c in title.chars() {
        match c {
            '(' | '[' | '（' | '【' => {
                if depth == 0 {
                    outside.push(' ');
                }
                depth += 1;
            }
            ')' | ']' | '）' | '】' if depth > 0 => depth -= 1,
            _ if depth == 0 => outside.push(c),
            _ => {}
        }
    }
    let base = [" - ", " – ", " — "]
        .into_iter()
        .fold(outside.as_str(), |s, sep| s.split(sep).next().unwrap_or(s));
    let mut cleaned = String::with_capacity(base.len());
    for (i, word) in base.split_whitespace().enumerate() {
        // Skip bare credits past the first word so titles like "Ft. Lauderdale" stay intact.
        if i > 0 && is_bare_credit(word) {
            break;
        }
        if !cleaned.is_empty() {
            cleaned.push(' ');
        }
        cleaned.push_str(word);
    }
    let end = cleaned
        .trim_end_matches(|c: char| c.is_whitespace() || ",-–—".contains(c))
        .len();
    cleaned.truncate(end);
    if cleaned.is_empty() {
        title.to_owned()
    } else {
        cleaned
    }
}

/// Each name a credit joins, as "A feat. B & C" is A, B and C, and
/// "BTS (防弹少年团)、Halsey" is all three.
pub(crate) fn credits(credit: &str) -> Vec<String> {
    let mut credit = folded(without_topic(credit));
    for join in CREDIT_JOINS {
        if credit.contains(join) {
            credit = credit.replace(join, ",");
        }
    }
    credit
        .split([',', '&', ';', '/', '、', '(', ')'])
        .map(|name| {
            name.chars()
                .filter(|c| c.is_alphanumeric())
                .collect::<String>()
        })
        .filter(|name| !name.is_empty())
        .collect()
}

/// Each token's id, one per word or per character of scripts written without
/// spaces, and when timed, each line's start on its first token.
#[derive(Default)]
struct Tokens {
    ids: Vec<usize>,
    /// Sorted `(token_index, line_start)` pairs for line starts; empty when untimed.
    starts: Vec<(u32, f64)>,
}

/// The lyrics' tokens, each named by `id`, stopping after the line that takes
/// them past `most`.
fn tokens(lyrics: &Lyrics, most: usize, mut id: impl FnMut(&str) -> usize) -> Tokens {
    let mut tokens = Tokens::default();
    let timed = lyrics.is_synced();
    let mut fold_buf = String::new();
    let mut join_buf = String::new();
    let first_start = |words: &[Vec<Word>], line: usize| {
        (words.get(line).and_then(|words| words.first()))
            .map_or(f64::INFINITY, |w| f64::from(w.start))
    };
    for (line, text) in lyrics.lines.iter().enumerate() {
        let first = tokens.ids.len();
        // Background vocals in sung order, as YouTube's lines hold them.
        let source: &str = match lyrics.background.get(line).filter(|b| !b.is_empty()) {
            Some(behind) => {
                join_buf.clear();
                if first_start(&lyrics.background_words, line) < first_start(&lyrics.words, line) {
                    join_buf.push_str(behind);
                    join_buf.push(' ');
                    join_buf.push_str(text);
                } else {
                    join_buf.push_str(text);
                    join_buf.push(' ');
                    join_buf.push_str(behind);
                }
                &join_buf
            }
            None => text,
        };
        folded_into(source, &mut fold_buf);
        for word in words(&fold_buf) {
            let mut from = 0;
            for (at, c) in word.char_indices().filter(|&(_, c)| stands_alone(c)) {
                if at > from {
                    tokens.ids.push(id(&word[from..at]));
                }
                from = at + c.len_utf8();
                tokens.ids.push(id(&word[at..from]));
            }
            if from < word.len() {
                tokens.ids.push(id(&word[from..]));
            }
        }
        if timed
            && tokens.ids.len() > first
            && let Some(&start) = lyrics.starts.get(line)
        {
            tokens.starts.push((first as u32, start));
        }
        if tokens.ids.len() > most {
            break;
        }
    }
    tokens
}

/// LCS length alone, so no traceback table: one bit-row plus a match mask per
/// id, for untimed comparisons that need no index pairs.
fn align_len(a: &[usize], b: &[usize]) -> usize {
    let (n, m) = (a.len(), b.len());
    if n == 0 || m == 0 {
        return 0;
    }
    let words = m.div_ceil(64);
    let ids = a.iter().max().map_or(0, |&id| id + 1);
    let mut masks = vec![0u64; ids * words];
    for (j, &id) in b.iter().enumerate() {
        if id < ids {
            masks[id * words + j / 64] |= 1 << (j % 64);
        }
    }
    let mut row = vec![!0u64; words];
    for &id in a {
        let mask = &masks[id * words..][..words];
        let mut carry = false;
        for (cell, &mask) in row.iter_mut().zip(mask) {
            let prev = *cell;
            let (sum, over) = prev.carrying_add(prev & mask, carry);
            carry = over;
            *cell = sum | (prev & !mask);
        }
    }
    row.iter().map(|w| w.count_zeros() as usize).sum()
}

/// The length of the longest common subsequence, calling `pair` with each pair
/// of indices it matches, in order. Bit-parallel (Hyyrö 2004) over both
/// reversed, so that tracing back pairs a repeat's first occurrence, as a diff
/// does: bit j of row i is clear where `b`'s (j + 1)th from last lengthens the
/// LCS of `a`'s last i and `b`'s last j. `a`'s ids index the masks, so must be
/// small, as interned ones are.
fn align(a: &[usize], b: &[usize], mut pair: impl FnMut(usize, usize)) -> usize {
    let (n, m) = (a.len(), b.len());
    let words = m.div_ceil(64);
    // Where in reversed `b` each of `a`'s ids is, as bits.
    let ids = a.iter().max().map_or(0, |&id| id + 1);
    let mut masks = vec![0u64; ids * words];
    for (j, &id) in b.iter().rev().enumerate() {
        if id < ids {
            masks[id * words + j / 64] |= 1 << (j % 64);
        }
    }
    let mut rows = vec![!0u64; (n + 1) * words];
    for (i, &id) in a.iter().rev().enumerate() {
        let (done, next) = rows.split_at_mut((i + 1) * words);
        let mask = &masks[id * words..][..words];
        let mut carry = false;
        for ((row, &prev), &mask) in next[..words].iter_mut().zip(&done[i * words..]).zip(mask) {
            let (sum, over) = prev.carrying_add(prev & mask, carry);
            carry = over;
            *row = sum | (prev & !mask);
        }
    }
    let (mut i, mut j, mut kept) = (n, m, 0);
    while i > 0 && j > 0 {
        if a[n - i] == b[m - j] {
            pair(n - i, m - j);
            i -= 1;
            j -= 1;
            kept += 1;
        } else if (rows[i * words + (j - 1) / 64] >> ((j - 1) % 64)) & 1 == 1 {
            j -= 1;
        } else {
            i -= 1;
        }
    }
    kept
}

/// Han, kana and hangul.
fn stands_alone(c: char) -> bool {
    matches!(u32::from(c), 0x1100..0x1200 | 0x2E80..0xA000 | 0xAC00..0xD7B0 | 0xF900..0xFB00 | 0x20000..)
}

/// Lower case, without accents, with full-width forms made plain and Chinese
/// in Simplified characters, as "ROSÉ" is "rose" and 周杰倫 is 周杰伦.
pub(crate) fn folded(text: &str) -> String {
    let mut plain = String::new();
    folded_into(text, &mut plain);
    plain
}

/// `folded` into `plain`, reusing its buffer.
fn folded_into(text: &str, plain: &mut String) {
    fold_into(text, plain);
    // ASCII holds no Chinese, so skip the scan.
    if !plain.is_ascii()
        && let Cow::Owned(simple) = simplified(plain)
    {
        *plain = simple;
    }
}

/// `folded` without the Simplified Chinese step, as artist names are matched.
pub(crate) fn folded_plain(text: &str) -> String {
    let mut plain = String::new();
    fold_into(text, &mut plain);
    plain
}

/// `folded_plain` into `plain`, so a caller folding often reuses one buffer.
pub(crate) fn fold_into(text: &str, plain: &mut String) {
    plain.clear();
    // Most lines are ASCII, which none of the rest would change.
    if text.is_ascii() {
        plain.push_str(text);
        plain.make_ascii_lowercase();
        return;
    }
    let marks = CanonicalCombiningClassMapBorrowed::new();
    plain.extend(
        DecomposingNormalizerBorrowed::new_nfkd()
            .normalize_iter(text.chars())
            .filter(|&c| marks.get_u8(c) == 0)
            .flat_map(char::to_lowercase),
    );
    // As case folding has them, so "Straße" is "STRASSE" and "σοφος" "ΣΟΦΟΣ".
    if plain.contains(['ß', 'ς']) {
        *plain = plain.replace('ß', "ss").replace('ς', "σ");
    }
    // Decomposing split hangul syllables into letters, which would each be a word.
    if let Cow::Owned(composed) = ComposingNormalizerBorrowed::new_nfc().normalize(plain) {
        *plain = composed;
    }
}

/// The folded text's runs of letters and digits.
fn words(folded: &str) -> impl Iterator<Item = &str> {
    folded
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
}

fn key(text: &str) -> String {
    let mut key = folded(text);
    key.retain(char::is_alphanumeric);
    key
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::ArtistRef;

    fn agrees(reference: &Lyrics, candidate: &Lyrics) -> bool {
        Reference::new(reference).agrees(candidate)
    }

    fn track(title: &str, artists: &[&str], duration: u32) -> Track {
        Track {
            id: "v".into(),
            title: title.into(),
            artists: artists
                .iter()
                .map(|&name| ArtistRef {
                    id: None,
                    name: name.into(),
                })
                .collect(),
            duration: Some(duration),
            ..Track::default()
        }
    }

    fn lucky() -> Track {
        track(
            "Get Lucky (feat. Pharrell Williams and Nile Rodgers)",
            &["Daft Punk"],
            369,
        )
    }

    #[test]
    fn titles_lose_credits_and_labels() {
        assert_eq!(
            title("Get Lucky (feat. Pharrell Williams and Nile Rodgers)"),
            "Get Lucky"
        );
        assert_eq!(title("Song [ft. Someone]"), "Song");
        assert_eq!(title("Song (with Someone)"), "Song");
        assert_eq!(title("Song feat. Someone & Another"), "Song");
        assert_eq!(title("Song (Official Music Video)"), "Song");
        assert_eq!(title("Song [Lyrics] (Audio)"), "Song");
        assert_eq!(title("Song (Official Visualiser) -"), "Song");
    }

    #[test]
    fn titles_keep_their_version() {
        assert_eq!(title("Song (Live) [feat. Someone]"), "Song (Live)");
        assert_eq!(title("Song feat. Someone (Live)"), "Song (Live)");
        assert_eq!(
            title("Song (Remix feat. Someone)"),
            "Song (Remix feat. Someone)"
        );
        assert_eq!(title("Ft. Lauderdale"), "Ft. Lauderdale");
        assert_eq!(title("Song (Sped Up)"), "Song (Sped Up)");
        assert_eq!(title("Song (Without You)"), "Song (Without You)");
        assert_eq!(
            title("(Official Video)"),
            "(Official Video)",
            "nothing would be left"
        );
    }

    #[test]
    fn recordings_keep_every_version_and_edition_word() {
        let bits = |title: &str| Recording::new(&track(title, &["Artist"], 200)).versions;
        assert_ne!(bits("Song ft. X acapella"), bits("Song"));
        assert_ne!(bits("Song ft. X Clean"), bits("Song"));
        assert_ne!(bits("Song (8D)"), bits("Song"));
        assert_eq!(bits("Song ft. X"), bits("Song"));
        assert_eq!(bits("Song (feat. Clean Bandit)"), bits("Song"));
        assert_ne!(bits("Song (Clean) (feat. Clean Bandit)"), bits("Song"));
    }

    #[test]
    fn a_videos_leading_names_must_be_the_songs() {
        let video = Recording::new(&Track {
            video: true,
            ..track(
                "Kygo & Whitney Houston - Higher Love",
                &["Kygo", "Whitney Houston"],
                200,
            )
        });
        let song = |artists: &[&str]| Recording::new(&track("Higher Love", artists, 200));
        assert!(!video.same_as(&song(&["Whitney Houston"])), "her solo song");
        assert!(video.same_as(&song(&["Kygo", "Whitney Houston"])));
        let credited = track("Higher Love (with Kygo)", &["Whitney Houston"], 200);
        assert!(
            video.same_as(&Recording::new(&credited)),
            "credited in the title"
        );
    }

    #[test]
    fn artist_is_the_first_without_topic() {
        assert_eq!(
            artist(&track("Song", &["Daft Punk - Topic", "Someone"], 200)).as_deref(),
            Some("Daft Punk")
        );
        assert_eq!(artist(&track("Song", &[], 200)), None);
    }

    // Asserts Windows' own behaviour (collation, Win32 error codes, file
    // sharing, drive letters or the bundled Win32 sort keys); off Windows the
    // behaviour under it does not exist to assert.
    #[cfg(windows)]
    #[test]
    fn same_song_despite_credits_and_script() {
        assert!(same_song(&lucky(), "Get Lucky", "Daft Punk", Some(369.4)));
        assert!(same_song(
            &track("アイドル", &["YOASOBI"], 213),
            "アイドル",
            "YOASOBI",
            Some(213.2)
        ));
        assert!(same_song(
            &track("Song - 2011 Remaster", &["Band"], 200),
            "Song",
            "Band",
            Some(200.0)
        ));
        assert!(same_song(
            &track("Song (Remix)", &["Band"], 200),
            "Song [Remix]",
            "band",
            Some(200.0)
        ));
        assert!(same_song(
            &track("Rosé", &["ROSÉ"], 200),
            "ROSE",
            "Rose",
            Some(200.0)
        ));
        assert!(
            same_song(
                &track("晴天", &["周杰倫"], 200),
                "晴天",
                "周杰伦",
                Some(200.0)
            ),
            "Traditional and Simplified"
        );
    }

    #[test]
    fn another_version_is_another_song() {
        assert!(!same_song(
            &lucky(),
            "Get Lucky (Drumless Edition)",
            "Daft Punk",
            Some(369.0)
        ));
        assert!(!same_song(
            &track("Dynamite", &["BTS"], 200),
            "Dynamite (Live)",
            "BTS",
            Some(200.0)
        ));
        assert!(!same_song(
            &track("Song (Remix)", &["Band"], 200),
            "Song",
            "Band",
            Some(200.0)
        ));
        assert!(!same_song(
            &track("アイドル", &["YOASOBI"], 213),
            "Idol",
            "YOASOBI",
            Some(213.0)
        ));
        assert!(
            !same_song(&track("✨", &["Band"], 200), "🪐", "Band", Some(200.0)),
            "symbols alone are still the name"
        );
        assert!(same_song(
            &track("✨ ", &["Band"], 200),
            "✨",
            "Band",
            Some(200.0)
        ));
        assert!(!same_song(
            &track("✨ (Live)", &["Band"], 200),
            "🪐 (Live)",
            "Band",
            Some(200.0)
        ));
        assert!(same_song(
            &track("✨ (feat. IU)", &["Band"], 200),
            "✨",
            "Band",
            Some(200.0)
        ));
    }

    #[test]
    fn artists_must_share_one() {
        assert!(same_song(
            &lucky(),
            "Get Lucky",
            "Pharrell Williams & Daft Punk",
            Some(369.0)
        ));
        assert!(same_song(
            &lucky(),
            "Get Lucky",
            "Someone x Daft Punk feat. Another",
            Some(369.0)
        ));
        assert!(same_song(
            &track("Song", &["Band - Topic"], 200),
            "Song",
            "Band",
            Some(200.0)
        ));
        assert!(same_song(
            &track("Song", &["Band"], 200),
            "Song",
            "Someone、Band",
            Some(200.0)
        ));
        assert!(same_song(
            &track("Dynamite", &["BTS"], 200),
            "Dynamite",
            "BTS (防弹少年团)",
            Some(200.0)
        ));
        assert!(!same_song(
            &lucky(),
            "Get Lucky",
            "Someone Else",
            Some(369.0)
        ));
    }

    #[test]
    fn lengths_must_be_known_and_close() {
        assert!(same_song(&lucky(), "Get Lucky", "Daft Punk", Some(372.0)));
        assert!(!same_song(&lucky(), "Get Lucky", "Daft Punk", Some(373.0)));
        assert!(!same_song(&lucky(), "Get Lucky", "Daft Punk", None));
        assert!(!same_song(
            &lucky(),
            "Get Lucky",
            "Daft Punk",
            Some(f64::NAN)
        ));
        let unknown = Track {
            duration: None,
            ..track("Song", &["Band"], 200)
        };
        assert!(!same_song(&unknown, "Song", "Band", Some(200.0)));
    }

    const LINES: [&str; 4] = [
        "Alpha beta gamma delta",
        "epsilon zeta eta theta",
        "iota kappa lambda mu",
        "nu xi omicron pi",
    ];
    const STARTS: [f64; 4] = [10.0, 14.0, 18.0, 22.0];

    fn lyrics(lines: &[&str], starts: &[f64]) -> Lyrics {
        Lyrics {
            lines: lines.iter().map(|&line| line.into()).collect(),
            starts: starts.to_vec(),
            ..Lyrics::default()
        }
    }

    #[test]
    fn same_words_in_time_agree() {
        let reference = lyrics(&LINES, &STARTS);
        assert!(agrees(&reference, &reference));
        assert!(agrees(
            &reference,
            &lyrics(&LINES, &STARTS.map(|start| start + 0.5))
        ));
        assert!(
            agrees(&lyrics(&LINES, &[]), &reference),
            "untimed words are compared alone"
        );
    }

    #[test]
    fn other_words_or_timing_disagree() {
        let reference = lyrics(&LINES, &STARTS);
        let other = [
            "one two three four",
            "five six seven eight",
            "nine ten eleven twelve",
            "thirteen fourteen fifteen sixteen",
        ];
        assert!(!agrees(&reference, &lyrics(&other, &STARTS)));
        assert!(!agrees(
            &reference,
            &lyrics(&LINES, &STARTS.map(|start| start + 3.0))
        ));
        assert!(
            !agrees(&lyrics(&["", "..."], &[]), &reference),
            "a reference without words agrees with nothing"
        );
    }

    #[test]
    fn lines_split_differently_still_agree() {
        let candidate = lyrics(
            &[
                "ALPHA, beta",
                "gamma delta!",
                "Epsilon zeta eta theta",
                "(iota) kappa lambda mu",
                "nu xi omicron pi",
            ],
            &[10.2, 12.0, 14.2, 18.2, 22.2],
        );
        assert!(agrees(&lyrics(&LINES, &STARTS), &candidate));
    }

    #[test]
    fn background_vocals_count_as_their_lines_words() {
        let reference = lyrics(&["Alpha (beta gamma delta)", "(epsilon zeta) eta"], &[]);
        let candidate = Lyrics {
            background: vec!["(beta gamma delta)".into(), "(epsilon zeta)".into()],
            ..lyrics(&["Alpha", "eta"], &[])
        };
        assert!(agrees(&reference, &candidate));
    }

    #[test]
    fn a_line_opening_with_its_background_still_gives_its_timing() {
        let reference = lyrics(&["(Ooh) alpha beta", "(Aah) gamma delta"], &[10.0, 14.0]);
        let word = |text: &str, start: f64| Word {
            byte_start: 0,
            byte_end: text.len() as u16,
            start: start as f32,
            end: (start + 1.0) as f32,
        };
        let candidate = |late: f64| Lyrics {
            words: vec![
                vec![word("alpha beta", 11.0 + late)],
                vec![word("gamma delta", 15.0 + late)],
            ],
            background: vec!["(Ooh)".into(), "(Aah)".into()],
            background_words: vec![
                vec![word("(Ooh)", 10.0 + late)],
                vec![word("(Aah)", 14.0 + late)],
            ],
            ..lyrics(&["alpha beta", "gamma delta"], &[10.0 + late, 14.0 + late])
        };
        assert!(agrees(&reference, &candidate(0.0)));
        assert!(
            !agrees(&reference, &candidate(3.0)),
            "out of time, though every line opens with its background"
        );
    }

    // Asserts Windows' own behaviour (collation, Win32 error codes, file
    // sharing, drive letters or the bundled Win32 sort keys); off Windows the
    // behaviour under it does not exist to assert.
    #[cfg(windows)]
    #[test]
    fn each_cjk_character_is_a_word() {
        let reference = lyrics(&["あいうえお かきくけこ", "さしすせそ"], &[5.0, 9.0]);
        assert!(agrees(
            &reference,
            &lyrics(&["あいう", "えおかきくけこさしすせそ"], &[5.1, 7.0])
        ));
        assert!(!agrees(
            &reference,
            &lyrics(&["たちつてと なにぬねの", "はひふへほ"], &[5.0, 9.0])
        ));
        // Only 我 and 你 are written alike in both scripts, so these agree only through the fold.
        assert!(agrees(
            &lyrics(&["我們說愛你", "聽見風聲"], &[]),
            &lyrics(&["我们说爱你", "听见风声"], &[])
        ));
        assert_eq!(folded("사랑해"), "사랑해", "hangul stays in syllables");
    }

    #[test]
    fn case_folds_fully() {
        assert_eq!(folded("STRASSE"), folded("Straße"));
        assert_eq!(folded("ΣΟΦΟΣ"), folded("σοφος"));
        assert_eq!(folded("ＲＯＳÉ"), "rose");
        assert_eq!(folded("It's 4AM, Baby"), "it's 4am, baby");
        assert_eq!(folded("4AM Café"), "4am cafe", "ASCII beside an accent");
    }

    #[test]
    fn a_reference_holds_against_many() {
        let reference = lyrics(&LINES, &STARTS);
        let other = lyrics(&["one two three four", "five six"], &[10.0, 14.0]);
        let late = lyrics(&LINES, &STARTS.map(|start| start + 3.0));
        let untimed = lyrics(&LINES, &[]);
        let held = Reference::new(&reference);
        let answers = [&reference, &other, &untimed, &late, &reference].map(|c| held.agrees(c));
        assert_eq!(answers, [true, false, true, false, true]);
    }

    #[test]
    fn repeats_pair_with_their_first() {
        let reference = lyrics(
            &["verse line here", "chorus line here", "chorus line here"],
            &[10.0, 18.0, 26.0],
        );
        let mut longer = reference.clone();
        longer.lines.push("chorus line here".into());
        longer.starts.push(34.0);
        assert!(agrees(&reference, &longer), "a site's extra chorus");
        assert!(agrees(&longer, &reference), "a chorus the site lacks");
    }

    // Asserts Windows' own behaviour (collation, Win32 error codes, file
    // sharing, drive letters or the bundled Win32 sort keys); off Windows the
    // behaviour under it does not exist to assert.
    #[cfg(windows)]
    #[test]
    fn simplifies_traditional_chinese() {
        assert_eq!(simplified("周杰倫"), "周杰伦");
        assert_eq!(simplified("我們說愛你"), "我们说爱你");
        assert_eq!(simplified("最後說什麼"), "最后说什么");
        assert_eq!(simplified("於是"), "于是");
        assert!(matches!(simplified("Song"), Cow::Borrowed("Song")));
    }

    #[test]
    fn odd_answers_disagree() {
        let reference = lyrics(&LINES, &STARTS);
        assert!(!agrees(&reference, &lyrics(&LINES, &[f64::NAN; 4])));
        let long = vec![LINES.join(" "); 20];
        let long: Vec<&str> = long.iter().map(String::as_str).collect();
        assert!(
            !agrees(&reference, &lyrics(&long, &[])),
            "far longer than the reference"
        );
        assert!(!agrees(&reference, &Lyrics::default()));
    }

    #[test]
    fn alignment_matches_a_full_table() {
        let mut seed = 7u64;
        let mut next = |below: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((seed >> 33) % below) as usize
        };
        for _ in 0..200 {
            let alphabet = 1 + next(12) as u64;
            let a: Vec<usize> = (0..next(150)).map(|_| next(alphabet)).collect();
            let b: Vec<usize> = (0..next(150)).map(|_| next(alphabet)).collect();
            let mut table = vec![vec![0; b.len() + 1]; a.len() + 1];
            for i in 1..=a.len() {
                for j in 1..=b.len() {
                    table[i][j] = if a[i - 1] == b[j - 1] {
                        table[i - 1][j - 1] + 1
                    } else {
                        table[i - 1][j].max(table[i][j - 1])
                    };
                }
            }
            let mut pairs = Vec::new();
            let kept = align(&a, &b, |i, j| pairs.push((i, j)));
            assert_eq!(kept, table[a.len()][b.len()]);
            assert_eq!(align_len(&a, &b), kept);
            assert_eq!(pairs.len(), kept);
            assert!(pairs.iter().all(|&(i, j)| a[i] == b[j]));
            assert!(pairs.windows(2).all(|w| w[0].0 < w[1].0 && w[0].1 < w[1].1));
        }
    }

    #[test]
    fn bare_title_strips_brackets_and_dash_suffixes() {
        assert_eq!(bare_title("Creep (Remastered)"), "Creep");
        assert_eq!(bare_title("Song [Live] - Acoustic"), "Song");
        assert_eq!(bare_title("夜に駆ける（Acoustic）"), "夜に駆ける");
        assert_eq!(bare_title("(Only Brackets)"), "(Only Brackets)");
    }

    // Asserts Windows' own behaviour (collation, Win32 error codes, file
    // sharing, drive letters or the bundled Win32 sort keys); off Windows the
    // behaviour under it does not exist to assert.
    #[cfg(windows)]
    #[test]
    fn song_title_strips_matching_artist_prefix_only_on_videos() {
        let video = Track {
            video: true,
            ..track("Artist & Friend - Song (Official Video)", &["Artist"], 200)
        };
        assert_eq!(song_title(&video), "Song (Official Video)");
        assert_eq!(bare_title(song_title(&video)), "Song");

        // non-video songs keep their own title even when it opens with the artist name
        let song = track("Artist - 2015 Remaster", &["Artist"], 200);
        assert_eq!(song_title(&song), "Artist - 2015 Remaster");

        let unrelated = Track {
            video: true,
            ..track("Song - Live", &["Artist"], 200)
        };
        assert_eq!(song_title(&unrelated), "Song - Live");

        let no_dash = Track {
            video: true,
            ..track("Artist Song", &["Artist"], 200)
        };
        assert_eq!(song_title(&no_dash), "Artist Song");

        let topic = Track {
            video: true,
            ..track("Daft Punk - Get Lucky", &["Daft Punk - Topic"], 200)
        };
        assert_eq!(song_title(&topic), "Get Lucky");

        let chinese = Track {
            video: true,
            ..track("周杰倫 - 晴天", &["周杰伦"], 200)
        };
        assert_eq!(song_title(&chinese), "晴天");

        let symbols = Track {
            video: true,
            ..track("!!! - Song", &["Artist"], 200)
        };
        assert_eq!(song_title(&symbols), "!!! - Song");
    }

    #[test]
    fn reference_agrees_enforces_absolute_max_token_cap() {
        let huge = std::iter::repeat_n("word", MAX_TOKENS + 1)
            .collect::<Vec<_>>()
            .join(" ");
        let plain = Lyrics::plain(&huge, "Source: Test".to_owned());
        assert!(!Reference::new(&plain).agrees(&plain));
    }
}
