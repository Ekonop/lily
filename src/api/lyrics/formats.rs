//! The lyrics formats other sites serve: Apple Music's TTML, LRC, and Tencent Music's KRC and QRC.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::mem;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use flate2::read::ZlibDecoder;
use roxmltree::{Document, Node};

use super::{Lyrics, Word};

/// More lines than any song has, which the panel would build every one of.
pub(super) const MAX_LINES: usize = 2000;
/// Likewise for words, each of which the panel draws as its own text.
pub(super) const MAX_WORDS: usize = 10_000;

/// Apple Music's TTML, word timed or line timed; `None` when the XML doesn't parse or holds no lines.
pub(super) fn ttml(text: &str, source: &str) -> Option<Lyrics> {
    // roxmltree refuses DTDs by default, so no entity can expand or reach outside the document.
    let document = Document::parse(text).ok()?;
    let mut reader = Reader::default();
    reader.walk(document.root());
    if reader.lines.is_empty() {
        return None;
    }
    // Ends only where every line has one, as YouTube's.
    let (starts, ends) = if reader.timed {
        let ends = reader.ends.into_iter().collect::<Option<_>>();
        (reader.starts, ends.unwrap_or_default())
    } else {
        Default::default()
    };
    let [translations, romanised] = reader.extras.map(|lines| or_empty(lines, String::is_empty));
    Some(Lyrics {
        lines: reader.lines,
        starts,
        ends,
        words: or_empty(reader.words, Vec::is_empty),
        translations,
        romanised,
        trailing: reader.trailing,
        background: or_empty(reader.background, String::is_empty),
        background_words: or_empty(reader.background_words, Vec::is_empty),
        source: source.to_owned(),
        ..Lyrics::default()
    })
}

/// Empty unless some line has one.
fn or_empty<T>(lines: Vec<T>, empty: impl Fn(&T) -> bool) -> Vec<T> {
    if lines.iter().all(empty) {
        Vec::new()
    } else {
        lines
    }
}

/// A clock value in seconds: "27.395", "1:05.20", "1:02:03.4", "12.3s" or "500ms".
fn seconds(clock: &str) -> Option<f64> {
    let value = if let Some(ms) = clock.strip_suffix("ms") {
        ms.parse::<f64>().ok()? / 1000.0
    } else if let Some(s) = clock.strip_suffix('s') {
        s.parse().ok()?
    } else {
        let mut parts = clock.split(':');
        let value = parts.by_ref().take(3).try_fold(0.0, |value, part| {
            Some(value * 60.0 + part.parse::<f64>().ok()?)
        })?;
        if parts.next().is_some() {
            return None;
        }
        value
    };
    (value.is_finite() && value >= 0.0).then_some(value)
}

/// A span as opened, with its times only when it has both.
struct Span {
    times: Option<(f64, f64)>,
    has_child: bool,
}

/// Indices into `Reader`'s extras.
const TRANSLATION: usize = 0;
const ROMANISED: usize = 1;

/// TTML read in document order, as a SAX parser sees it.
#[derive(Default)]
struct Reader<'a> {
    lines: Vec<String>,
    starts: Vec<f64>,
    ends: Vec<Option<f64>>,
    words: Vec<Vec<Word>>,
    /// Each line's translation and romanisation.
    extras: [Vec<String>; 2],
    background: Vec<String>,
    background_words: Vec<Vec<Word>>,
    trailing: Vec<usize>,
    timed: bool,
    /// The head's singers; the first of them to sing leads.
    persons: HashSet<&'a str>,
    lead: Option<&'a str>,
    agent: Option<&'a str>,
    // Only <body>'s <p> is sung; <head> holds the extras by line key.
    in_body: bool,
    in_line: bool,
    /// The head's first translation and romanisation, by line key.
    by_key: [HashMap<&'a str, String>; 2],
    /// The head's translation or romanisation being read.
    section: Option<usize>,
    key: Option<&'a str>,
    /// The line's own translation and romanisation spans.
    inline: [String; 2],
    begin: Option<f64>,
    end: Option<f64>,
    line_text: String,
    line_words: Vec<Word>,
    line_overflow: bool,
    /// Text since the last span boundary, its whitespace collapsed.
    pending: String,
    // Saved text, words, pending buffer, and overflow flag for whichever track isn't active.
    aside: (String, Vec<Word>, String, bool),
    /// How many spans hold the open background span.
    background_depth: Option<usize>,
    spans: Vec<Span>,
}

impl<'a> Reader<'a> {
    /// Visits every node without recursion, so deep nesting can't exhaust the stack.
    fn walk(&mut self, root: Node<'a, '_>) {
        let mut node = root;
        loop {
            let read = self.open(node);
            if read && let Some(child) = node.first_child() {
                node = child;
                continue;
            }
            if read {
                self.close(node);
            }
            loop {
                if node == root {
                    return;
                }
                if let Some(sibling) = node.next_sibling() {
                    node = sibling;
                    break;
                }
                let Some(parent) = node.parent() else { return };
                node = parent;
                self.close(node);
            }
        }
    }

    /// Whether to read the children: extras aren't sung.
    fn open(&mut self, node: Node<'a, '_>) -> bool {
        if node.is_text() {
            if self.in_line {
                collapse(node.text().unwrap_or_default(), &mut self.pending);
            }
            return false;
        }
        match node.tag_name().name() {
            "body" => self.in_body = true,
            "agent" if !self.in_body => {
                let (mut kind, mut id) = (None, None);
                for attr in node.attributes() {
                    match attr.name() {
                        "type" if kind.is_none() => kind = Some(attr.value()),
                        "id" if id.is_none() => id = Some(attr.value()),
                        _ => {}
                    }
                }
                if kind == Some("person") {
                    self.persons.extend(id);
                }
            }
            name @ ("translation" | "transliteration") if !self.in_body => {
                let kind = if name == "translation" {
                    TRANSLATION
                } else {
                    ROMANISED
                };
                // Only the first language's, unread past it.
                if !self.by_key[kind].is_empty() {
                    return false;
                }
                self.section = Some(kind);
            }
            "text" if let Some(kind) = self.section => {
                if let Some(key) = attribute(node, "for") {
                    self.by_key[kind]
                        .entry(key)
                        .or_insert_with(|| text_of(node));
                }
                return false;
            }
            "p" if self.in_body => {
                self.in_line = true;
                let (mut begin, mut end, mut key, mut agent) = (None, None, None, None);
                for attr in node.attributes() {
                    match attr.name() {
                        "begin" if begin.is_none() => begin = Some(attr.value()),
                        "end" if end.is_none() => end = Some(attr.value()),
                        "key" if key.is_none() => key = Some(attr.value()),
                        "agent" if agent.is_none() => agent = Some(attr.value()),
                        _ => {}
                    }
                }
                self.begin = begin.and_then(seconds);
                self.end = end.and_then(seconds);
                self.key = key;
                self.agent = agent;
            }
            "span" if self.in_line => {
                let (mut role, mut begin, mut end) = (None, None, None);
                for attr in node.attributes() {
                    match attr.name() {
                        "role" if role.is_none() => role = Some(attr.value()),
                        "begin" if begin.is_none() => begin = Some(attr.value()),
                        "end" if end.is_none() => end = Some(attr.value()),
                        _ => {}
                    }
                }
                let kind = match role {
                    Some("x-translation") => Some(TRANSLATION),
                    Some("x-roman") => Some(ROMANISED),
                    _ => None,
                };
                if let Some(kind) = kind {
                    // The background's own go unread.
                    if self.inline[kind].is_empty() && self.background_depth.is_none() {
                        self.inline[kind] = text_of(node);
                    }
                    return false;
                }
                self.flush();
                if role == Some("x-bg") && self.background_depth.is_none() {
                    self.background_depth = Some(self.spans.len());
                    self.swap_aside();
                    // Apart from an earlier background.
                    collapse(" ", &mut self.pending);
                }
                if let Some(parent) = self.spans.last_mut() {
                    parent.has_child = true;
                }
                self.spans.push(Span {
                    times: begin.and_then(seconds).zip(end.and_then(seconds)),
                    has_child: false,
                });
            }
            _ => {}
        }
        true
    }

    fn close(&mut self, node: Node) {
        match node.tag_name().name() {
            "body" => self.in_body = false,
            "translation" | "transliteration" => self.section = None,
            "p" if self.in_line => self.end_line(),
            "span" if self.in_line => {
                self.end_span();
                if self.background_depth == Some(self.spans.len()) {
                    self.swap_aside();
                    self.background_depth = None;
                }
            }
            _ => {}
        }
    }

    /// As a background span opens or closes.
    fn swap_aside(&mut self) {
        mem::swap(&mut self.line_text, &mut self.aside.0);
        mem::swap(&mut self.line_words, &mut self.aside.1);
        mem::swap(&mut self.pending, &mut self.aside.2);
        mem::swap(&mut self.line_overflow, &mut self.aside.3);
    }

    /// The innermost timed spans are the words; any other span's text is untimed.
    fn end_span(&mut self) {
        let Some(Span {
            times: Some((start, end)),
            has_child: false,
        }) = self.spans.pop()
        else {
            self.flush();
            return;
        };
        // A leading space belongs after the word before, or nowhere on the first.
        let rest = if let Some(rest) = self.pending.strip_prefix(' ') {
            if let Some(last) = self.line_words.last_mut()
                && !self.line_text.ends_with(' ')
            {
                self.line_text.push(' ');
                if let Ok(byte_end) = u16::try_from(self.line_text.len()) {
                    last.byte_end = byte_end;
                } else {
                    self.line_overflow = true;
                }
            }
            rest
        } else {
            self.pending.as_str()
        };
        if !rest.is_empty() {
            let lo = self.line_text.len();
            self.line_text.push_str(rest);
            let hi = self.line_text.len();
            if let (Ok(byte_start), Ok(byte_end)) = (u16::try_from(lo), u16::try_from(hi)) {
                self.line_words.push(Word {
                    byte_start,
                    byte_end,
                    start: start as f32,
                    end: end as f32,
                });
            } else {
                self.line_overflow = true;
            }
        }
        self.pending.clear();
    }

    fn end_line(&mut self) {
        // A `<p>` nested in a background span (malformed) closes that too.
        if self.background_depth.take().is_some() {
            self.swap_aside();
        }
        let (mut text, mut words) = self.finish();
        self.swap_aside();
        let (mut behind, mut behind_words) = self.finish();
        // A background alone stands as the line.
        if text.is_empty() {
            mem::swap(&mut text, &mut behind);
            mem::swap(&mut words, &mut behind_words);
        }
        if !text.is_empty() {
            let first = |words: &[Word]| {
                words
                    .first()
                    .map_or(f64::INFINITY, |word| f64::from(word.start))
            };
            let start = (self.begin.unwrap_or(f64::INFINITY))
                .min(first(&words))
                .min(first(&behind_words));
            self.timed |= start.is_finite();
            if let Some(agent) = self.agent.filter(|agent| self.persons.contains(agent))
                && *self.lead.get_or_insert(agent) != agent
            {
                self.trailing.push(self.lines.len());
            }
            let start = if start.is_finite() {
                start
            } else {
                self.starts.last().copied().unwrap_or(0.0)
            };
            for (kind, extras) in self.extras.iter_mut().enumerate() {
                let mut extra = mem::take(&mut self.inline[kind]);
                if extra.is_empty() {
                    extra = self
                        .key
                        .and_then(|key| self.by_key[kind].remove(key))
                        .unwrap_or_default();
                }
                // A copy of the line adds nothing.
                extras.push(if extra == text { String::new() } else { extra });
            }
            self.lines.push(text);
            self.starts.push(start);
            self.ends.push(self.end);
            self.words.push(words);
            self.background.push(behind);
            self.background_words.push(behind_words);
        }
        self.in_line = false;
        self.inline = Default::default();
        self.spans.clear();
    }

    /// The line's text and words read so far, without a trailing space.
    fn finish(&mut self) -> (String, Vec<Word>) {
        self.flush();
        let mut words = mem::take(&mut self.line_words);
        let mut text = mem::take(&mut self.line_text);
        let overflow = mem::take(&mut self.line_overflow);
        if words.is_empty() && text.is_empty() {
            text = self.pending.trim().to_owned();
        } else {
            if overflow {
                words.clear();
            }
            if text.ends_with(' ') {
                text.pop();
                if let Some(last) = words.last_mut()
                    && let Ok(len) = u16::try_from(text.len())
                {
                    last.byte_end = last.byte_end.min(len);
                }
            }
        }
        self.pending.clear();
        (text, words)
    }

    /// Untimed text, such as a space or comma, joins the word before; before the first word it waits, and is the
    /// whole line if no word comes.
    fn flush(&mut self) {
        if !self.pending.is_empty() && (!self.line_words.is_empty() || !self.line_text.is_empty()) {
            collapse(&self.pending, &mut self.line_text);
            if let Some(last) = self.line_words.last_mut() {
                if let Ok(byte_end) = u16::try_from(self.line_text.len()) {
                    last.byte_end = byte_end;
                } else {
                    self.line_overflow = true;
                }
            }
            self.pending.clear();
        }
    }
}

/// Appends `text` with each whitespace run, pretty-printed newlines included, collapsed to one space.
fn collapse(text: &str, to: &mut String) {
    for c in text.chars() {
        if !c.is_whitespace() {
            to.push(c);
        } else if !to.ends_with(' ') {
            to.push(' ');
        }
    }
}

/// All the text within `node`, its whitespace collapsed and trimmed.
fn text_of(node: Node) -> String {
    let mut text = String::new();
    for part in node.descendants().filter(Node::is_text) {
        collapse(part.text().unwrap_or_default(), &mut text);
    }
    // `collapse` leaves at most one space at either end.
    if text.ends_with(' ') {
        text.pop();
    }
    if text.starts_with(' ') {
        text.remove(0);
    }
    text
}

/// Prefixes differ by host (tt:, itunes:, lrc:, ttm:), so attributes are matched by local name.
fn attribute<'a>(node: Node<'a, '_>, name: &str) -> Option<&'a str> {
    node.attributes()
        .find(|attribute| attribute.name() == name)
        .map(|attribute| attribute.value())
}

/// Line-synced LRC, sung word by word where enhanced `<mm:ss.xx>` stamps time a line's words.
pub(super) fn lrc(text: &str, source: &str) -> Option<Lyrics> {
    let mut timed: Vec<(f64, String, Vec<Word>)> = Vec::new();
    let mut offset = 0.0;
    let mut starts = Vec::new();
    for line in lines(text) {
        let mut rest = line;
        starts.clear();
        // `[00:12.00][01:30.00]chorus` is one line sung at each stamp.
        while let Some((stamp, after)) =
            rest.strip_prefix('[').and_then(|rest| rest.split_once(']'))
            && let Some(start) = stamp_seconds(stamp)
        {
            starts.push(start);
            // Here, so neither a hostile line's stamps nor the copies made for them grow unchecked.
            if timed.len() + starts.len() > MAX_LINES {
                return None;
            }
            rest = after.trim_start();
        }
        let Some((&last, earlier)) = starts.split_last() else {
            // Milliseconds; a positive offset shows the lines sooner.
            if let Some(ms) = offset_tag(line).map(str::trim).and_then(whole) {
                offset = ms / 1000.0;
            }
            continue;
        };
        let (mut shown, mut words) = unstamped(rest, last);
        // A bare stamp is a pause, which YouTube Music shows as a note.
        if shown.is_empty() {
            shown.push('♪');
        }
        // Word stamps are the song's own times, so they can't fit a line sung at several.
        if !earlier.is_empty() {
            words = Vec::new();
        }
        timed.extend(
            earlier
                .iter()
                .map(|&start| (start, shown.clone(), Vec::new())),
        );
        timed.push((last, shown, words));
    }
    if timed.is_empty() {
        return None;
    }
    // Stable, so lines sharing a start keep the file's order.
    timed.sort_by(|a, b| a.0.total_cmp(&b.0));
    let shift = |at: f64| (at - offset).max(0.0);
    let mut lyrics = Lyrics {
        lines: Vec::with_capacity(timed.len()),
        starts: Vec::with_capacity(timed.len()),
        words: Vec::with_capacity(timed.len()),
        source: source.to_owned(),
        ..Lyrics::default()
    };
    for (start, line, mut words) in timed {
        if offset != 0.0 {
            for word in &mut words {
                word.start = shift(f64::from(word.start)) as f32;
                word.end = shift(f64::from(word.end)) as f32;
            }
            lyrics.starts.push(shift(start));
        } else {
            lyrics.starts.push(start);
        }
        lyrics.lines.push(line);
        lyrics.words.push(words);
    }
    // A last word with no closing stamp is sung until its line ends.
    for i in 0..lyrics.words.len() {
        let end = lyrics.line_end(i) as f32;
        if let Some(word) = lyrics.words[i].last_mut()
            && word.end <= word.start
        {
            word.end = end.max(word.start);
        }
    }
    // Too many words loses only the word timing, not the synced lines.
    if lyrics.words.iter().map(Vec::len).sum::<usize>() > MAX_WORDS {
        lyrics.words = Vec::new();
    }
    lyrics.words = or_empty(lyrics.words, Vec::is_empty);
    Some(lyrics)
}

/// `mm:ss`, `mm:ss.xx`, `mm:ss.xxx` or `mm:ss:xx`, as one division of exact integers so `13.13` equals its
/// literal; three-digit parts can't overflow.
fn stamp_seconds(stamp: &str) -> Option<f64> {
    let mut parts = stamp.split([':', '.']);
    let minutes = digits(parts.next()?)?;
    let whole = digits(parts.next()?)?;
    let (fraction, places) = match parts.next() {
        Some(part) => (digits(part)?, part.len()),
        None => (0, 0),
    };
    if parts.next().is_some() {
        return None;
    }
    let scale = 10u32.pow(places as u32);
    Some(f64::from((minutes * 60 + whole) * scale + fraction) / f64::from(scale))
}

/// One to three ASCII digits.
fn digits(part: &str) -> Option<u32> {
    if !(1..=3).contains(&part.len()) {
        return None;
    }
    part.bytes().try_fold(0, |n, b| {
        b.is_ascii_digit().then(|| n * 10 + u32::from(b - b'0'))
    })
}

/// The line's text less its word stamps, and its words: each runs from its stamp to the next, which
/// is also when it ends. Stamps running backwards, or timing nothing, leave the line's own timing.
fn unstamped(body: &str, line_start: f64) -> (String, Vec<Word>) {
    let mut rest = body.trim_start();
    let mut text = String::with_capacity(rest.len());
    // Where each stamp falls in the text, and its time.
    let mut stamps: Vec<(usize, f32)> = Vec::new();
    while let Some(open) = rest.find('<') {
        let after = &rest[open + 1..];
        // A stamp is at most 11 characters, so a stray `<` never scans the rest of the line.
        if let Some(close) = after.bytes().take(12).position(|b| b == b'>')
            && let Some(at) = stamp_seconds(&after[..close])
        {
            text.push_str(&rest[..open]);
            stamps.push((text.len(), at as f32));
            rest = &after[close + 1..];
            // `Alpha <00:01.40> beta` keeps one space between the words.
            if text.chars().next_back().is_none_or(char::is_whitespace) {
                rest = rest.trim_start();
            }
        } else {
            text.push_str(&rest[..=open]);
            rest = after;
        }
    }
    text.push_str(rest);
    text.truncate(text.trim_end().len());
    // Text before the first stamp is sung from the line's start.
    if stamps.first().is_some_and(|&(at, _)| at > 0) {
        stamps.insert(0, (0, line_start as f32));
    }
    let ordered = stamps.windows(2).all(|pair| pair[0].1 <= pair[1].1);
    if !ordered || u16::try_from(text.len()).is_err() {
        return (text, Vec::new());
    }
    let mut words = Vec::with_capacity(stamps.len());
    for (i, &(lo, start)) in stamps.iter().enumerate() {
        let (hi, end) = stamps
            .get(i + 1)
            .map_or((text.len(), start), |&(hi, end)| (hi.min(text.len()), end));
        // An end stamp, or one straight after another, times no text of its own.
        if lo < hi {
            words.push(Word {
                byte_start: lo as u16,
                byte_end: hi as u16,
                start,
                end,
            });
        }
    }
    // A lone stamp at the start times no word, so the line isn't taken for word-synced.
    if words.iter().all(|w| w.end <= w.start) {
        words = Vec::new();
    }
    (text, words)
}

/// `[lineMs,lengthMs]<offsetMs,lengthMs,0>word…`, each word timed from its line's start.
pub(super) fn krc(text: &str, source: &str) -> Option<Lyrics> {
    tencent(text, source, |body, line_ms, line, words| {
        let mut rest = body;
        while let Some((timing, next)) = rest
            .strip_prefix('<')
            .and_then(|inner| inner.split_once('>'))
        {
            let end = next.find('<').unwrap_or(next.len());
            if let Some((at, length)) = stamp(timing, 3) {
                append(&next[..end], line_ms + at, length, line, words);
            }
            rest = &next[end..];
        }
    })
}

/// `[lineMs,lengthMs]word(startMs,lengthMs)…`, each word timed from the song's start.
pub(super) fn qrc(text: &str, source: &str) -> Option<Lyrics> {
    tencent(text, source, |body, _, line, words| {
        let mut rest = body;
        // A word's text runs to its stamp; brackets that aren't a stamp, as in "(oh)", are words' own.
        while let Some((text, start, length, after)) = qrc_stamp(rest) {
            if let (Some(start), Some(length)) = (whole(start), whole(length)) {
                append(text, start, length, line, words);
            }
            rest = after;
        }
    })
}

/// The `LyricContent` of QQ Music's QRC document, read by hand, as an XML parser would fold its lines into one.
pub(super) fn qrc_content(xml: &str) -> Option<String> {
    let (_, content) = xml.split_once("LyricContent=\"")?;
    let (content, _) = content.split_once('"')?;
    Some(unescaped(content).into_owned())
}

/// The text of a KRC download's base64 `content`; `None` unless it unmasks to a zlib stream.
pub(super) fn krc_text(content: &str) -> Option<String> {
    let mut data = STANDARD.decode(content).ok()?;
    if !data.starts_with(b"krc1") {
        return None;
    }
    let masked = &mut data[4..];
    for (byte, key) in masked.iter_mut().zip(KRC_KEY.iter().cycle()) {
        *byte ^= key;
    }
    let mut text = Vec::with_capacity(masked.len().saturating_mul(4).min(KRC_LIMIT));
    ZlibDecoder::new(&*masked)
        .take(KRC_LIMIT as u64 + 1)
        .read_to_end(&mut text)
        .ok()?;
    // The download is the network's to choose, so a small stream can't inflate without bound.
    if text.len() > KRC_LIMIT {
        return None;
    }
    Some(
        String::from_utf8(text)
            .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()),
    )
}

/// The mask every KuGou client shares.
const KRC_KEY: [u8; 16] = [
    0x40, 0x47, 0x61, 0x77, 0x5E, 0x32, 0x74, 0x47, 0x51, 0x36, 0x31, 0x2D, 0xCE, 0xD2, 0x6E, 0x69,
];

/// Far more than any song's lyrics inflate to.
const KRC_LIMIT: usize = 1 << 20;

struct Row {
    start: f64,
    length: f64,
    line: String,
    words: Vec<(usize, usize, f64, f64)>,
}

/// The lines with timed words, less the "title - artist" line and credits both sites open with: those are laid
/// end to end from the start, all of one made-up length, as sung lines never are.
fn tencent(
    text: &str,
    source: &str,
    words: impl Fn(&str, f64, &mut String, &mut Vec<(usize, usize, f64, f64)>),
) -> Option<Lyrics> {
    let mut rows: Vec<Row> = Vec::new();
    let mut offset = 0.0;
    for line in lines(text) {
        // A positive offset shows the lines sooner, as in LRC.
        if let Some(ms) = offset_tag(line).and_then(whole) {
            offset = ms;
            continue;
        }
        let Some((stamp_text, body)) = line.strip_prefix('[').and_then(|rest| rest.split_once(']'))
        else {
            continue;
        };
        let Some((start, length)) = stamp(stamp_text, 2) else {
            continue;
        };
        let mut line_text = String::new();
        let mut found = Vec::new();
        words(body, start, &mut line_text, &mut found);
        if found.is_empty() {
            continue;
        }
        let trimmed = line_text.trim_end().len();
        line_text.truncate(trimmed);
        if let Some(last) = found.last_mut() {
            last.1 = last.1.min(trimmed);
        }
        rows.push(Row {
            start,
            length,
            line: line_text,
            words: found,
        });
    }
    // Stable, so lines sharing a start keep the file's order.
    rows.sort_by(|a, b| a.start.total_cmp(&b.start));
    if let Some(first) = rows.first()
        && first.start < 1000.0
        && first.line.contains(" - ")
    {
        let length = first.length;
        let credits = 1 + rows
            .windows(2)
            .take_while(|pair| {
                (pair[1].start - pair[0].start - pair[0].length).abs() <= 20.0
                    && (pair[1].length - length).abs() <= 20.0
            })
            .count();
        rows.drain(..credits);
    }
    if rows.is_empty() {
        return None;
    }
    let seconds = |ms: f64| (ms - offset).max(0.0) / 1000.0;
    let mut lyrics = Lyrics {
        lines: Vec::with_capacity(rows.len()),
        starts: Vec::with_capacity(rows.len()),
        words: Vec::with_capacity(rows.len()),
        source: source.to_owned(),
        ..Lyrics::default()
    };
    for row in rows {
        let words = if row.line.len() <= usize::from(u16::MAX) {
            row.words
                .into_iter()
                .filter(|&(lo, hi, _, _)| lo < hi)
                .map(|(lo, hi, s, e)| Word {
                    byte_start: lo as u16,
                    byte_end: hi as u16,
                    start: seconds(s) as f32,
                    end: seconds(e) as f32,
                })
                .collect()
        } else {
            Vec::new()
        };
        lyrics.lines.push(row.line);
        lyrics.starts.push(seconds(row.start));
        lyrics.words.push(words);
    }
    lyrics.words = or_empty(lyrics.words, Vec::is_empty);
    Some(lyrics)
}

/// The first two of exactly `count` comma-separated whole numbers, empty fields skipped as Swift's `split` does.
fn stamp(text: &str, count: usize) -> Option<(f64, f64)> {
    let mut fields = text.split(',').filter(|field| !field.is_empty());
    let (start, length) = (fields.next()?, fields.next()?);
    if fields.count() + 2 != count {
        return None;
    }
    Some((whole(start)?, whole(length)?))
}

/// Times are whole milliseconds, read as integers so "inf", "nan" or hex can't get through.
fn whole(ms: &str) -> Option<f64> {
    ms.parse::<i64>().ok().map(|ms| ms as f64)
}

/// The first `(start,length)` stamp: the text before it, its two numbers, and the text after.
fn qrc_stamp(text: &str) -> Option<(&str, &str, &str, &str)> {
    text.match_indices('(').find_map(|(open, _)| {
        let (start, rest) = leading_digits(&text[open + 1..])?;
        let (length, rest) = leading_digits(rest.strip_prefix(',')?)?;
        Some((&text[..open], start, length, rest.strip_prefix(')')?))
    })
}

/// A non-empty run of ASCII digits and the text after it.
fn leading_digits(text: &str) -> Option<(&str, &str)> {
    let end = text
        .bytes()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(text.len());
    (end > 0).then(|| text.split_at(end))
}

/// A space timed alone joins the word before, as a line's text is its words joined. Times stay in milliseconds
/// for `tencent` to convert.
fn append(
    text: &str,
    start: f64,
    length: f64,
    line: &mut String,
    words: &mut Vec<(usize, usize, f64, f64)>,
) {
    let text = unescaped(text);
    if text.chars().all(char::is_whitespace) {
        if let Some(last) = words.last_mut() {
            line.push_str(&text);
            last.1 = line.len();
        }
    } else {
        let piece = if words.is_empty() {
            text.trim_start()
        } else {
            text.as_ref()
        };
        let lo = line.len();
        line.push_str(piece);
        let hi = line.len();
        words.push((lo, hi, start, start + length));
    }
}

/// XML's five entities; none decodes to an `&`-led name, so one pass matches replacing them in turn.
fn unescaped(text: &str) -> Cow<'_, str> {
    const ENTITIES: [(&str, char); 5] = [
        ("&apos;", '\''),
        ("&quot;", '"'),
        ("&lt;", '<'),
        ("&gt;", '>'),
        ("&amp;", '&'),
    ];
    if !text.contains('&') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let (entity, c) = ENTITIES
            .iter()
            .find(|(entity, _)| rest.starts_with(entity))
            .copied()
            .unwrap_or(("&", '&'));
        out.push(c);
        rest = &rest[entity.len()..];
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// The value of an `[offset:ms]` tag.
fn offset_tag(line: &str) -> Option<&str> {
    line.strip_prefix("[offset:")?.split(']').next()
}

/// The lines after any byte order mark, split at every newline Swift's `isNewline` knows, empty ones dropped.
fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.strip_prefix('\u{FEFF}')
        .unwrap_or(text)
        .split([
            '\n', '\r', '\u{0B}', '\u{0C}', '\u{85}', '\u{2028}', '\u{2029}',
        ])
        .filter(|line| !line.is_empty())
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::Compression;
    use flate2::write::ZlibEncoder;

    use super::*;

    fn word_line(parts: &[(&str, f32, f32)]) -> Vec<Word> {
        let mut offset = 0usize;
        parts
            .iter()
            .map(|&(text, start, end)| {
                let lo = offset;
                offset += text.len();
                Word {
                    byte_start: lo as u16,
                    byte_end: offset as u16,
                    start,
                    end,
                }
            })
            .collect()
    }

    fn owned(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|&line| line.to_owned()).collect()
    }

    /// lrc.red's document shape, with dummy words.
    fn document(body: &str, head: &str, timing: &str) -> Option<Lyrics> {
        ttml(
            &format!(
                r#"<tt xmlns="http://www.w3.org/ns/ttml" xmlns:lrc="http://lrc.red/lyric-ttml-internal" xmlns:ttm="http://www.w3.org/ns/ttml#metadata" lrc:timing="{timing}" xml:lang="en"><head><metadata><ttm:agent type="person" xml:id="v1"/><sourceMetadata xmlns="http://lrc.red/lyric-ttml-internal" leadingSilence="0">{head}</sourceMetadata></metadata></head><body dur="1:00.000"><div begin="1.000" end="9.000" lrc:songPart="Verse">
{body}
</div></body></tt>"#
            ),
            "Source: Apple Music",
        )
    }

    #[test]
    fn reads_words_with_syllables_and_the_spaces_between() {
        let read = document(
            r#"<p begin="1.200" end="3.000" lrc:key="L1" ttm:agent="v1"><span begin="1.000" end="1.500">Lorem</span> <span begin="1.500" end="1.750">ip</span><span begin="1.750" end="2.000">sum</span> <span begin="2.000" end="2.500">dolor</span>, <span begin="2.500" end="3.000">sit</span></p>
<p begin="4.000" end="5.000" lrc:key="L2" ttm:agent="v1"><span begin="4.000" end="5.000">Amet</span></p>"#,
            "",
            "Word",
        )
        .unwrap();
        let words = vec![
            word_line(&[
                ("Lorem ", 1.0, 1.5),
                ("ip", 1.5, 1.75),
                ("sum ", 1.75, 2.0),
                ("dolor, ", 2.0, 2.5),
                ("sit", 2.5, 3.0),
            ]),
            word_line(&[("Amet", 4.0, 5.0)]),
        ];
        let expected = Lyrics {
            lines: owned(&["Lorem ipsum dolor, sit", "Amet"]),
            starts: vec![1.0, 4.0],
            ends: vec![3.0, 5.0],
            words,
            source: "Source: Apple Music".to_owned(),
            ..Lyrics::default()
        };
        assert_eq!(read, expected);
        assert!(read.is_word_synced());
    }

    #[test]
    fn reads_the_heads_first_translation_and_romanisation_by_line() {
        let head = r#"<translations><translation type="replacement" xml:lang="en-US"><text for="L1"><span begin="1.000" end="2.000" xmlns="http://www.w3.org/ns/ttml">Other</span></text><text for="L2">Same</text></translation><translation xml:lang="fr"><text for="L1">Autre</text><text for="L3">Encore</text></translation></translations><transliterations><transliteration xml:lang="ko-Latn"><text for="L1"><span begin="1.000" end="2.000" xmlns="http://www.w3.org/ns/ttml">Roman</span> <span ttm:role="x-bg" xmlns="http://www.w3.org/ns/ttml"><span begin="2.000" end="2.500">(echo)</span></span></text></transliteration></transliterations>"#;
        let body = r#"<p begin="1.000" end="2.000" lrc:key="L1"><span begin="1.000" end="2.000">Lorem</span></p>
<p begin="3.000" end="4.000" lrc:key="L2">Same</p>
<p begin="5.000" end="6.000" lrc:key="L3">Ipsum</p>"#;
        let read = document(body, head, "Word").unwrap();
        assert_eq!(read.lines, ["Lorem", "Same", "Ipsum"]);
        assert_eq!(read.words[0], word_line(&[("Lorem", 1.0, 2.0)]));
        assert_eq!(
            read.translations,
            ["Other", "", ""],
            "the same line is left out"
        );
        assert_eq!(read.romanised, ["Roman (echo)", "", ""]);
        let plain = document(body, "", "Word").unwrap();
        assert!(plain.translations.is_empty() && plain.romanised.is_empty());
    }

    #[test]
    fn reads_background_vocals_apart_and_takes_translated_spans_aside() {
        let body = r#"<p begin="1.000" end="2.500"><span begin="1.000" end="1.500">Lorem</span> <span ttm:role="x-bg"><span begin="1.400" end="2.000">(Ip-</span><span begin="2.000" end="2.500">sum)</span><span ttm:role="x-translation">Fond</span></span><span ttm:role="x-translation" xml:lang="fr"><span begin="1.000" end="2.000">Autre</span></span><span ttm:role="x-roman">Roma</span></p>"#;
        let head = r#"<translations><translation xml:lang="fr"><text for="L1">Tête</text></translation></translations>"#;
        let read = document(&body.replace("<p ", r#"<p lrc:key="L1" "#), head, "Word").unwrap();
        assert_eq!(read.lines, ["Lorem"]);
        assert_eq!(read.words, [word_line(&[("Lorem", 1.0, 1.5)])]);
        assert_eq!(read.background, ["(Ip-sum)"]);
        assert_eq!(
            read.background_words,
            [word_line(&[("(Ip-", 1.4, 2.0), ("sum)", 2.0, 2.5)])]
        );
        assert_eq!(
            read.translations,
            ["Autre"],
            "the line's own over the head's"
        );
        assert_eq!(read.romanised, ["Roma"]);
    }

    #[test]
    fn a_line_nested_in_a_background_ends_it() {
        let read = ttml(
            r#"<tt xmlns="http://www.w3.org/ns/ttml" xmlns:ttm="http://www.w3.org/ns/ttml#metadata"><body><div>
<p begin="1.000" end="2.000"><span begin="1.000" end="1.500">Lorem</span> <span ttm:role="x-bg"><p begin="1.500" end="2.000">(Ip)</p></span></p>
<p begin="3.000" end="4.000"><span begin="3.000" end="4.000">Amet</span></p>
</div></body></tt>"#,
            "",
        )
        .unwrap();
        assert_eq!(read.lines, ["Lorem", "Amet"]);
        assert_eq!(read.background, ["(Ip)", ""]);
        assert_eq!(read.words[1], word_line(&[("Amet", 3.0, 4.0)]));
    }

    #[test]
    fn puts_a_duets_second_singer_on_the_right() {
        let read = ttml(
            r#"<tt xmlns="http://www.w3.org/ns/ttml" xmlns:ttm="http://www.w3.org/ns/ttml#metadata"><head><metadata><ttm:agent type="person" xml:id="v2"/><ttm:agent type="person" xml:id="v1"/><ttm:agent type="group" xml:id="v1000"/></metadata></head><body><div>
<p begin="1.000" end="2.000" ttm:agent="v1">One</p>
<p begin="3.000" end="4.000" ttm:agent="v2">Two</p>
<p begin="5.000" end="6.000" ttm:agent="v1000">Both</p>
<p begin="7.000" end="9.000" ttm:agent="v2"><span ttm:role="x-bg"><span begin="7.000" end="8.000">(Oh)</span></span></p>
<p begin="9.500" end="11.000" ttm:agent="v1"><span ttm:role="x-bg"><span begin="9.000" end="9.500">(Ah)</span></span> <span begin="10.000" end="11.000">Three</span></p>
</div></body></tt>"#,
            "",
        )
        .unwrap();
        assert_eq!(read.lines, ["One", "Two", "Both", "(Oh)", "Three"]);
        assert_eq!(
            read.trailing,
            [1, 3],
            "the first to sing leads; a group isn't one"
        );
        assert_eq!(
            read.background,
            ["", "", "", "", "(Ah)"],
            "alone, it's the line"
        );
        assert_eq!(read.words[3], word_line(&[("(Oh)", 7.0, 8.0)]));
        assert_eq!(read.starts[4], 9.0, "from its background");
    }

    #[test]
    fn reads_line_timed_documents() {
        let body = r#"<p begin="1.000" end="2.000">Lorem ipsum</p>
<p begin="00:00:03.500" end="4.000">
    Dolor,
    sit &amp; amet
</p>"#;
        let read = document(body, "", "Line").unwrap();
        let expected = Lyrics {
            lines: owned(&["Lorem ipsum", "Dolor, sit & amet"]),
            starts: vec![1.0, 3.5],
            ends: vec![2.0, 4.0],
            source: "Source: Apple Music".to_owned(),
            ..Lyrics::default()
        };
        assert_eq!(read, expected);
        assert!(read.is_synced());
        let open = r#"<p begin="1.000" end="2.000">Lorem</p><p begin="3.000">Ipsum</p>"#;
        let open = document(open, "", "Line").unwrap();
        assert!(open.ends.is_empty(), "ends only where every line has one");
        let untimed = document("<p>Lorem</p><p>Ipsum</p>", "", "None").unwrap();
        assert!(!untimed.is_synced(), "unsynced without any times");
    }

    #[test]
    fn matches_prefixed_names_and_keeps_lines_without_words() {
        let read = ttml(
            r#"<tt:tt xmlns:tt="http://www.w3.org/ns/ttml" xmlns:itunes="http://music.apple.com/lyric-ttml-internal" itunes:timing="Word"><tt:head/><tt:body><tt:div>
  <tt:p begin="1.000" end="2.000"><tt:span begin="1.000" end="1.500">Lorem</tt:span>
    <tt:span begin="1.500" end="2.000">ipsum</tt:span>
  </tt:p>
  <tt:p begin="3.000" end="4.000">Dolor</tt:p>
</tt:div></tt:body></tt:tt>"#,
            "",
        )
        .unwrap();
        assert_eq!(read.lines, ["Lorem ipsum", "Dolor"]);
        assert_eq!(
            read.words,
            [
                word_line(&[("Lorem ", 1.0, 1.5), ("ipsum", 1.5, 2.0)]),
                vec![]
            ]
        );
        assert!(read.is_word_synced());
    }

    #[test]
    fn reads_clock_values() {
        assert_eq!(seconds("27.395"), Some(27.395));
        assert_eq!(seconds("1:05.25"), Some(65.25));
        assert_eq!(seconds("1:02:03.5"), Some(3723.5));
        assert_eq!(seconds("00:00:00.458"), Some(0.458));
        assert_eq!(seconds("12.5s"), Some(12.5));
        assert_eq!(seconds("500ms"), Some(0.5));
        assert_eq!(seconds(""), None);
        assert_eq!(seconds("soon"), None);
        assert_eq!(seconds("1:02:03:04"), None);
    }

    #[test]
    fn malformed_or_empty_is_none() {
        assert_eq!(
            ttml(r#"<tt><body><p begin="1.000">Lorem</body></tt>"#, ""),
            None
        );
        assert_eq!(ttml("{}", ""), None);
        assert_eq!(document("", "", "Word"), None);
    }

    #[test]
    fn reads_every_stamp_of_a_line() {
        let lyrics = lrc(
            "[00:01.50]One\n[00:03.00] [00:05.250]Chorus\n[00:04.00][Two]",
            "S",
        );
        let expected = Lyrics {
            lines: owned(&["One", "Chorus", "[Two]", "Chorus"]),
            starts: vec![1.5, 3.0, 4.0, 5.25],
            source: "S".to_owned(),
            ..Lyrics::default()
        };
        assert_eq!(lyrics, Some(expected));
    }

    #[test]
    fn skips_metadata_and_honours_the_offset() {
        let text = "[ar:Someone]\r\n[ti:Something]\r\n[length:03:19.13]\r\n[offset:+500]\r\n[00:02.00]One\r\n[01:00.00]Two\r\n";
        let expected = Lyrics {
            lines: owned(&["One", "Two"]),
            starts: vec![1.5, 59.5],
            ..Lyrics::default()
        };
        assert_eq!(lrc(text, ""), Some(expected));
        assert_eq!(
            lrc("\u{FEFF}[00:01.00]One", "").unwrap().lines,
            ["One"],
            "a byte order mark"
        );
    }

    #[test]
    fn reads_stamps_as_their_literals() {
        let lyrics = lrc("[00:13.13]Alpha\n[00:16.56]\n[00:27.16]Beta", "").unwrap();
        assert_eq!(lyrics.starts, [13.13, 16.56, 27.16]);
    }

    #[test]
    fn times_words_by_their_stamps() {
        let lyrics = lrc(
            "[00:01.00]<00:01.00>Alpha <00:01.40>beta<00:02.00>\n[00:02.00] <00:02.00> Gamma <00:02.50> delta\n[00:03.00]a <3 b",
            "",
        )
        .unwrap();
        assert_eq!(lyrics.lines, ["Alpha beta", "Gamma delta", "a <3 b"]);
        assert_eq!(
            lyrics.words,
            [
                word_line(&[("Alpha ", 1.0, 1.4), ("beta", 1.4, 2.0)]),
                // No end stamp, so the last word runs to the next line.
                word_line(&[("Gamma ", 2.0, 2.5), ("delta", 2.5, 3.0)]),
                Vec::new(),
            ]
        );
    }

    #[test]
    fn plain_lrc_has_no_words() {
        let lyrics = lrc("[00:01.00]Alpha beta\n[00:02.00]a <3 b", "").unwrap();
        assert!(lyrics.words.is_empty());
    }

    #[test]
    fn words_keep_the_text_before_them_and_the_offset() {
        let lyrics = lrc(
            "[offset:500]\n[00:02.00]Oh, <00:02.50>yeah<00:03.00><00:03.50> now<00:04.00>",
            "",
        )
        .unwrap();
        assert_eq!(lyrics.lines, ["Oh, yeah now"]);
        assert_eq!(lyrics.starts, [1.5]);
        assert_eq!(
            lyrics.words,
            [word_line(&[
                ("Oh, ", 1.5, 2.0),
                ("yeah", 2.0, 2.5),
                (" now", 3.0, 3.5)
            ])]
        );
    }

    #[test]
    fn too_many_word_stamps_keep_the_lines() {
        let stamp = |at: u32| format!("{:02}:{:02}.{:02}", at / 6000, at / 100 % 60, at % 100);
        let text: String = (0..1000u32)
            .map(|i| {
                let words: String = (0..11)
                    .map(|j| format!("<{}>w ", stamp(i * 100 + j * 8)))
                    .collect();
                format!("[{}]{words}\n", stamp(i * 100))
            })
            .collect();
        let lyrics = lrc(&text, "").unwrap();
        assert_eq!(lyrics.lines.len(), 1000);
        assert!(lyrics.words.is_empty() && lyrics.within_limits());
    }

    #[test]
    fn malformed_word_stamps_fall_back_to_the_line() {
        let lyrics = lrc(
            "[00:01.00]<00:02.00>Back <00:01.00>wards\n[00:03.00][00:09.00]<00:03.00>Twice <00:03.50>sung\n[00:05.00]<00:05.00>Fine <0x:05.50>still\n[00:06.00]Too <00:05.50>soon",
            "",
        )
        .unwrap();
        assert_eq!(
            lyrics.lines,
            [
                "Back wards",
                "Twice sung",
                "Fine <0x:05.50>still",
                "Too soon",
                "Twice sung"
            ]
        );
        // A bad stamp is text, leaving one stamp that times nothing; a word before its line is backwards.
        assert!(lyrics.words.is_empty());
    }

    #[test]
    fn sorts_by_start_keeping_the_files_order() {
        let lyrics = lrc("[00:05.00]Late\n[00:01.00]Early\n[00:05.00]Also late", "");
        let expected = Lyrics {
            lines: owned(&["Early", "Late", "Also late"]),
            starts: vec![1.0, 5.0, 5.0],
            ..Lyrics::default()
        };
        assert_eq!(lyrics, Some(expected));
    }

    #[test]
    fn a_bare_stamp_is_a_pause() {
        let lyrics = lrc("[00:01.00]One\n[00:04.00]\n[00:09.00]  \n", "").unwrap();
        assert_eq!(lyrics.lines, ["One", "♪", "♪"]);
    }

    #[test]
    fn too_many_lines_is_none() {
        let stamps = "[00:01.00]".repeat(MAX_LINES + 1);
        assert_eq!(lrc(&format!("{stamps}Chorus"), ""), None);
    }

    #[test]
    fn unstamped_text_is_none() {
        assert_eq!(lrc("", ""), None);
        assert_eq!(
            lrc("[ar:Someone]\nplain words\n[0:xx]not a stamp", ""),
            None
        );
    }

    /// Made-up lyrics, compressed and masked by a script apart from the decoder: a title line and a credit, laid
    /// end to end with one length as KuGou lays them, then two sung lines.
    const DOWNLOAD: &str = concat!(
        "a3JjMTjbGsglTQAO96N6RKC8yyswOT8Nch0jMzMnZe1/ekra+ENF48GkItsLVFQtrMmGcdpdebOEKpzfSy7ZNRbzWrLAQ0H1VIh+cdcwQQN8q9I1",
        "kWdil/iq9xLV0SaI2olHscA/dxfP0oibhcqNeV6gbfkJAWe/6AiSUzUSGw0XSvoz0k/QpZYmmEVKdSHu0h6nRREMTb9xhFpByDADZcl2fAia9Pgs",
        "zr4O/TUTHjrOGZMl7w==",
    );

    fn sung() -> Lyrics {
        Lyrics {
            lines: owned(&["Alpha beta it's", "晴天"]),
            starts: vec![10.0, 12.0],
            words: vec![
                word_line(&[
                    ("Alpha ", 10.0, 10.5),
                    ("beta ", 10.5, 11.0),
                    ("it's", 11.25, 12.0),
                ]),
                word_line(&[("晴", 12.0, 12.5), ("天", 12.5, 13.0)]),
            ],
            source: "S".to_owned(),
            ..Lyrics::default()
        }
    }

    #[test]
    fn reads_kugous_lines_word_by_word() {
        let text = krc_text(DOWNLOAD).unwrap();
        assert_eq!(krc(&text, "S"), Some(sung()));
    }

    #[test]
    fn reads_qqs_lines_word_by_word() {
        let xml = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
            <QrcInfos><LyricInfo LyricCount=\"1\"><Lyric_1 LyricType=\"1\" LyricContent=\"[ti:Dummy Song]\n\
            [offset:0]\n\
            [0,1500]Dummy Song(0,500) - (500,500)Dummy Artist(1000,500)\n\
            [1500,1500]Words: (1500,700)Someone(2200,800)\n\
            [10000,2000]Alpha (10000,500)beta(10500,500) (11000,250)it&apos;s(11250,750)\n\
            [12000,1000]晴(12000,500)天(12500,500)\n\
            \"/></LyricInfo></QrcInfos>";
        let text = qrc_content(xml).unwrap();
        assert_eq!(qrc(&text, "S"), Some(sung()));
    }

    #[test]
    fn honours_the_offset() {
        let lyrics = krc("[offset:500]\n[1000,500]<0,500,0>One", "");
        let expected = Lyrics {
            lines: owned(&["One"]),
            starts: vec![0.5],
            words: vec![word_line(&[("One", 0.5, 1.0)])],
            ..Lyrics::default()
        };
        assert_eq!(lyrics, Some(expected));
    }

    #[test]
    fn keeps_sung_lines_that_look_like_credits() {
        let duet = krc(
            "[1000,500]<0,500,0>男：<500,500,0>One\n[2000,500]<0,500,0>合：<500,500,0>Two",
            "",
        )
        .unwrap();
        assert_eq!(duet.lines, ["男：One", "合：Two"]);
        let later = krc("[9000,500]<0,500,0>Now - then", "").unwrap();
        assert_eq!(later.lines, ["Now - then"], "a title-like line sung later");
        let title = qrc("[0,900]Me - you(0,900)\n[950,2000]Sung(950,2000)", "").unwrap();
        assert_eq!(title.lines, ["Sung"], "the title alone");
    }

    #[test]
    fn anything_else_is_none() {
        assert_eq!(krc_text("not base64"), None);
        assert_eq!(krc_text(&STANDARD.encode("krc2abcdef")), None);
        assert_eq!(
            krc_text(&STANDARD.encode("krc1abcdef")),
            None,
            "not a zlib stream once unmasked"
        );
        assert_eq!(
            krc(
                "[ti:Song]\n[0,500]<0,500,0>Song - Band\n[500,500]<0,500,0>Lyrics by: Someone\n[2000,500]",
                ""
            ),
            None
        );
        assert_eq!(qrc_content("<QrcInfos/>"), None);
        assert_eq!(
            krc("[inf,500]<0,500,0>One\n[1000,500]<nan,500,0>Two", ""),
            None,
            "times that aren't whole numbers"
        );
        // Oversized lines drop word timing cleanly instead of leaving all-empty rows.
        let huge = format!(
            "[1000,500]<0,500,0>{}",
            "a".repeat(usize::from(u16::MAX) + 1)
        );
        let parsed = krc(&huge, "S").unwrap();
        assert!(parsed.words.is_empty());
        assert!(!parsed.is_word_synced());
    }

    #[test]
    fn caps_the_inflated_size() {
        let download = |size| {
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(&vec![b'a'; size]).unwrap();
            let stream = encoder.finish().unwrap();
            let mut data = b"krc1".to_vec();
            data.extend(
                stream
                    .iter()
                    .zip(KRC_KEY.iter().cycle())
                    .map(|(byte, key)| byte ^ key),
            );
            STANDARD.encode(data)
        };
        assert_eq!(
            krc_text(&download(KRC_LIMIT)).map(|text| text.len()),
            Some(KRC_LIMIT)
        );
        assert_eq!(krc_text(&download(KRC_LIMIT + 1)), None);
    }
}
