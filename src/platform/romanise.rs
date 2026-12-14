//! Lyrics in Latin letters through Windows' ICU, with its Japanese analyser
//! for kanji, which ICU reads as Mandarin; a Windows without them goes without.

use std::{
    collections::HashMap,
    ffi::c_void,
    ptr::{NonNull, null, null_mut},
    sync::OnceLock,
};

use windows::{
    Globalization::JapanesePhoneticAnalyzer,
    Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
};
use windows_sys::w;

use crate::api::lyrics::is_break;

/// Kana, without the marks Chinese lyrics borrow.
const KANA: [(u32, u32); 6] = [
    (0x3041, 0x309F),
    (0x30A1, 0x30FA),
    (0x30FD, 0x30FF),
    (0x31F0, 0x31FF),
    (0xFF66, 0xFF6F),
    (0xFF71, 0xFF9D),
];
const HAN: [(u32, u32); 2] = [(0x3400, 0x4DBF), (0x4E00, 0x9FFF)];
/// Scripts that transliterate well besides Han: Greek, Cyrillic, Armenian,
/// Georgian and Hangul. Not those written without most vowels, as Arabic.
const TRANSLITERABLE: [(u32, u32); 7] = [
    (0x0370, 0x03FF),
    (0x0400, 0x058F),
    (0x10A0, 0x10FF),
    (0x1100, 0x11FF),
    (0x1F00, 0x1FFF),
    (0x3130, 0x318F),
    (0xAC00, 0xD7AF),
];
/// Abjads, Hebrew to Arabic, all written right to left. Skips FE00-FE6F, as
/// emoji carry its variation selectors.
const RIGHT_TO_LEFT: [(u32, u32); 3] = [(0x0590, 0x08FF), (0xFB1D, 0xFDFF), (0xFE70, 0xFEFC)];
/// Indic to Khmer scripts, which ICU reads badly, so Google does, as abjads.
const INDIC: [(u32, u32); 2] = [(0x0900, 0x109F), (0x1780, 0x17FF)];

fn within(ranges: &[(u32, u32)], c: char) -> bool {
    ranges
        .iter()
        .any(|&(low, high)| (low..=high).contains(&u32::from(c)))
}

fn transliterable(c: char) -> bool {
    within(&TRANSLITERABLE, c) || within(&HAN, c)
}

/// Kana or kanji, the only text a Japanese reading changes.
fn reads_in_japanese(text: &str) -> bool {
    !text.is_ascii() && text.chars().any(|c| within(&KANA, c) || within(&HAN, c))
}

fn has_kana(text: &str) -> bool {
    !text.is_ascii() && text.chars().any(|c| within(&KANA, c))
}

/// Whether any line would come out differently, so Romanisation is offered.
/// By script alone, as ICU loads off the UI thread; every Windows Lily runs
/// on has it.
pub fn wanted(lines: &[String]) -> bool {
    lines.iter().any(|line| {
        if line.is_ascii() {
            return false;
        }
        line.chars().any(|c| {
            within(&KANA, c) || transliterable(c) || within(&RIGHT_TO_LEFT, c) || within(&INDIC, c)
        })
    })
}

/// Whether `line` is in a script only Google reads, for when `romanised` left it unread.
pub fn online(line: &str) -> bool {
    if line.is_ascii() {
        return false;
    }
    line.chars()
        .any(|c| within(&RIGHT_TO_LEFT, c) || within(&INDIC, c))
}

/// Whether `text` reads right to left, by its first letter.
pub fn right_to_left(text: &str) -> bool {
    if text.is_ascii() {
        return false;
    }
    (text.chars().find(|c| c.is_alphabetic())).is_some_and(|c| within(&RIGHT_TO_LEFT, c))
}

/// Each line in Latin letters, `""` where already or unreadable; blocks.
/// Kana anywhere make the song Japanese, as Chinese lyrics seldom hold any.
pub fn romanised(lines: &[String]) -> Vec<String> {
    LATIN.with(|latin| {
        let Some(latin) = latin.as_ref() else {
            return vec![String::new(); lines.len()];
        };
        let japanese = lines.iter().any(|line| has_kana(line));
        // The analyser is single-threaded, so wants this thread's apartment.
        // SAFETY: paired with `CoUninitialize` below only if it succeeded.
        let apartment =
            japanese && unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
        let mut read: Vec<String> = Vec::with_capacity(lines.len());
        let mut seen: HashMap<&str, usize> = HashMap::with_capacity(lines.len());
        let mut yomi_buf: Vec<u16> = Vec::new();
        let mut scratch: Vec<u16> = Vec::new();
        for line in lines {
            if let Some(&first) = seen.get(line.as_str()) {
                read.push(read[first].clone());
                continue;
            }
            let out = if line.is_ascii() || is_break(line) {
                None
            } else if japanese && reads_in_japanese(line) {
                read_japanese(line, latin, &mut yomi_buf, &mut scratch)
            } else if line.chars().any(transliterable) {
                latin.apply_with(line, &mut scratch)
            } else {
                None
            };
            let idx = read.len();
            read.push(out.filter(|r| r != line).unwrap_or_default());
            seen.insert(line.as_str(), idx);
        }
        if apartment {
            // SAFETY: this thread's own, set up above; nothing of it is kept.
            unsafe { CoUninitialize() };
        }
        read
    })
}

/// The most the analyser reads at once, in characters.
const ANALYSED: usize = 100;

/// Word by word, spaced apart. Only the Japanese runs go to the analyser, as it
/// widens other text ("ｈｅｙ！"); the rest stays as written. Kana alone go
/// through ICU where the analyser reads nothing, as without Windows' Japanese.
fn read_japanese(
    line: &str,
    latin: &Transliterator,
    yomi_buf: &mut Vec<u16>,
    scratch: &mut Vec<u16>,
) -> Option<String> {
    let mut read = String::with_capacity(line.len() * 2);
    let mut after_japanese = false;
    for (japanese, run) in runs(line) {
        let after_word = read.chars().next_back().is_some_and(char::is_alphanumeric);
        if !japanese {
            if after_japanese && run.starts_with(char::is_alphanumeric) {
                read.push(' ');
            }
            read.push_str(run);
            after_japanese = false;
            continue;
        }
        yomi_buf.clear();
        let mut any_phoneme = false;
        for piece in pieces(run, ANALYSED) {
            let words = JapanesePhoneticAnalyzer::GetWords(&piece.into()).ok()?;
            if words.Size().ok()? == 0 {
                return (!line.chars().any(|c| within(&HAN, c)))
                    .then(|| latin.apply_with(line, scratch))
                    .flatten();
            }
            for phoneme in &words {
                let yomi = phoneme.YomiText().ok()?;
                if any_phoneme {
                    yomi_buf.push(0x0020u16);
                }
                yomi_buf.extend_from_slice(&yomi);
                any_phoneme = true;
            }
        }
        if any_phoneme {
            if after_word {
                read.push(' ');
            }
            read.push_str(&latin.apply_utf16(yomi_buf, scratch)?);
        }
        after_japanese = true;
    }
    Some(read)
}

/// Part of a Japanese run: kana, kanji, and the marks that join them in a word.
fn japanese(c: char) -> bool {
    within(&KANA, c) || within(&HAN, c) || matches!(c, '\u{3005}' | '\u{30FC}')
}

/// `line` in runs of Japanese and of anything else, each with which it is.
fn runs(line: &str) -> impl Iterator<Item = (bool, &str)> {
    let mut rest = line;
    std::iter::from_fn(move || {
        let kind = japanese(rest.chars().next()?);
        let end = rest.find(|c| japanese(c) != kind).unwrap_or(rest.len());
        let (run, after) = rest.split_at(end);
        rest = after;
        Some((kind, run))
    })
}

/// `text` in pieces of at most `most` characters, each cut after its last
/// space where it has one.
fn pieces(text: &str, most: usize) -> impl Iterator<Item = &str> {
    let mut rest = text;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let end = rest.char_indices().nth(most).map_or(rest.len(), |(at, _)| {
            rest[..at]
                .char_indices()
                .rfind(|(_, c)| c.is_whitespace())
                .map_or(at, |(space, c)| space + c.len_utf8())
        });
        let (piece, after) = rest.split_at(end);
        rest = after;
        Some(piece)
    })
}

type Open = unsafe extern "C" fn(
    *const u16,
    i32,
    i32,
    *const u16,
    i32,
    *mut c_void,
    *mut i32,
) -> *mut c_void;
type Transliterate =
    unsafe extern "C" fn(*const c_void, *mut u16, *mut i32, i32, i32, *mut i32, *mut i32);
type Close = unsafe extern "C" fn(*mut c_void);

/// The few ICU functions used.
struct Icu {
    open: Open,
    transliterate: Transliterate,
    close: Close,
}

fn icu() -> Option<&'static Icu> {
    static FOUND: OnceLock<Option<Icu>> = OnceLock::new();
    FOUND
        .get_or_init(|| {
            let library = w!("icu.dll");
            // SAFETY: a null-terminated literal, and ICU's own signatures.
            unsafe {
                Some(Icu {
                    open: super::system_function(library, c"utrans_openU")?,
                    transliterate: super::system_function(library, c"utrans_transUChars")?,
                    close: super::system_function(library, c"utrans_close")?,
                })
            }
        })
        .as_ref()
}

/// ICU's errors are above zero; warnings below count as success.
const BUFFER_OVERFLOW: i32 = 15;

struct Transliterator {
    icu: &'static Icu,
    handle: NonNull<c_void>,
}

impl Transliterator {
    fn new(icu: &'static Icu, id: &str) -> Option<Self> {
        let id: Vec<u16> = id.encode_utf16().collect();
        let mut status = 0;
        // SAFETY: `id` outlives the call and its length is given; no rules
        // and no parse error are asked for.
        let handle = unsafe {
            (icu.open)(
                id.as_ptr(),
                id.len() as i32,
                0,
                null(),
                0,
                null_mut(),
                &mut status,
            )
        };
        let handle = NonNull::new(handle).filter(|_| status <= 0)?;
        Some(Self { icu, handle })
    }

    fn apply(&self, text: &str) -> Option<String> {
        let mut scratch = Vec::new();
        self.apply_with(text, &mut scratch)
    }

    fn apply_with(&self, text: &str, scratch: &mut Vec<u16>) -> Option<String> {
        scratch.clear();
        scratch.extend(text.encode_utf16());
        let input_len = scratch.len();
        // Room for Han's syllables at the first try, more should it ask.
        let mut capacity = input_len * 8 + 16;
        loop {
            scratch.resize(capacity, 0);
            let (mut length, mut limit, mut status) = (input_len as i32, input_len as i32, 0);
            // SAFETY: `scratch` holds `capacity` units, the first `length` of
            // them the text; ICU writes within it and reports the new length.
            unsafe {
                (self.icu.transliterate)(
                    self.handle.as_ptr(),
                    scratch.as_mut_ptr(),
                    &mut length,
                    capacity as i32,
                    0,
                    &mut limit,
                    &mut status,
                );
            }
            match status {
                BUFFER_OVERFLOW if (length as usize) > capacity => {
                    capacity = length as usize;
                    scratch.clear();
                    scratch.extend(text.encode_utf16());
                }
                ..=0 => {
                    let len = usize::try_from(length).ok()?.min(capacity);
                    return Some(String::from_utf16_lossy(&scratch[..len]));
                }
                _ => return None,
            }
        }
    }

    fn apply_utf16(&self, input: &[u16], scratch: &mut Vec<u16>) -> Option<String> {
        let input_len = input.len();
        // Room for Han's syllables at the first try, more should it ask.
        let mut capacity = input_len * 8 + 16;
        loop {
            scratch.clear();
            scratch.reserve(capacity);
            scratch.extend_from_slice(input);
            scratch.resize(capacity, 0);
            let (mut length, mut limit, mut status) = (input_len as i32, input_len as i32, 0);
            // SAFETY: `scratch` holds `capacity` units, the first `length` of
            // them the text; ICU writes within it and reports the new length.
            unsafe {
                (self.icu.transliterate)(
                    self.handle.as_ptr(),
                    scratch.as_mut_ptr(),
                    &mut length,
                    capacity as i32,
                    0,
                    &mut limit,
                    &mut status,
                );
            }
            match status {
                BUFFER_OVERFLOW if (length as usize) > capacity => capacity = length as usize,
                ..=0 => {
                    let len = usize::try_from(length).ok()?.min(capacity);
                    return Some(String::from_utf16_lossy(&scratch[..len]));
                }
                _ => return None,
            }
        }
    }
}

impl Drop for Transliterator {
    fn drop(&mut self) {
        // SAFETY: opened by `new` and closed only here.
        unsafe { (self.icu.close)(self.handle.as_ptr()) }
    }
}

/// Whether `text` holds a letter outside Latin, the only text Any-Latin changes,
/// so callers can skip ICU, and stay on the UI thread, for everything else.
pub fn needs_latin(text: &str) -> bool {
    !text.is_ascii()
        && text
            .chars()
            .any(|c| u32::from(c) >= 0x250 && c.is_alphabetic())
}

thread_local! {
    /// Opening Any-Latin is slow, so each worker keeps one until it exits.
    static LATIN: Option<Transliterator> =
        icu().and_then(|icu| Transliterator::new(icu, "Any-Latin"));
}

/// `text` in Latin letters, or `None` where it has nothing to change or ICU is missing.
pub fn to_latin(text: &str) -> Option<String> {
    if !needs_latin(text) {
        return None;
    }
    LATIN.with(|latin| latin.as_ref()?.apply(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(lines: &[&str]) -> Vec<String> {
        romanised(&lines.iter().map(|&l| l.to_owned()).collect::<Vec<_>>())
    }

    #[test]
    fn offers_romanisation_only_for_scripts_it_reads() {
        let wants =
            |lines: &[&str]| wanted(&lines.iter().map(|&l| l.to_owned()).collect::<Vec<_>>());
        assert!(wants(&["Walking home tonight", "Под дождём"]));
        assert!(wants(&["山上的风"]));
        assert!(wants(&["そらへ"]));
        assert!(!wants(&["Walking home tonight", "♪"]));
        assert!(wants(&["على الطريق"]), "read online");
        assert!(!wants(&["Hi ❤️"]), "an emoji's variation selector");
    }

    #[test]
    fn leaves_abjads_and_indic_scripts_to_google() {
        for line in [
            "على الطريق",
            "שלום",
            "नमस्ते",
            "வணக்கம்",
            "สวัสดี",
            "សួស្តី",
            "မင်္ဂလာပါ",
        ] {
            assert!(online(line), "{line}");
        }
        for line in ["Walking home", "мир", "そら", "山", "Hi ❤️"] {
            assert!(!online(line), "{line}");
        }
    }

    #[test]
    fn reads_direction_from_the_first_letter() {
        for line in ["على الطريق", "שלום עולם", "(2) حبيبي, baby", "ﻻ"] {
            assert!(right_to_left(line), "{line}");
        }
        for line in [
            "Walking home",
            "baby حبيبي",
            "山上的风",
            "そらへ",
            "",
            "♪ 123",
        ] {
            assert!(!right_to_left(line), "{line}");
        }
    }

    #[test]
    fn cuts_long_lines_for_the_analyser_after_a_space() {
        let cut = |text, most| pieces(text, most).collect::<Vec<_>>();
        assert_eq!(cut("そらへ", 5), ["そらへ"]);
        assert_eq!(cut("あい うえお", 4), ["あい ", "うえお"]);
        assert_eq!(cut("あいうえお", 2), ["あい", "うえ", "お"], "no space");
        assert!(cut("", 4).is_empty());
    }

    #[test]
    fn splits_japanese_from_other_text() {
        let split = |line| runs(line).collect::<Vec<_>>();
        assert_eq!(
            split("Hey! ラーメンと川, ok"),
            [(false, "Hey! "), (true, "ラーメンと川"), (false, ", ok")]
        );
        assert!(split("").is_empty());
    }

    #[test]
    fn romanises_only_what_isnt_latin() {
        if icu().is_none() {
            return;
        }
        assert_eq!(read(&["мир", "Walking home", "♪", ""]), ["mir", "", "", ""]);
        assert_eq!(read(&["山"]), ["shān"]);
        assert_eq!(
            read(&["そら", "мир"]),
            ["sora", "mir"],
            "other scripts in a Japanese song"
        );
        // Without Windows' Japanese, kanji go unread rather than as Mandarin.
        let japanese = read(&["Hey! 山と川, ok", "そら"]);
        assert!(
            ["Hey! yama to kawa, ok", ""].contains(&japanese[0].as_str()),
            "{japanese:?}"
        );
    }

    #[test]
    fn to_latin_skips_latin_and_reads_other_scripts() {
        for text in ["", "Walking home 123", "Beyoncé Ærøskøbing", "♪ 123"] {
            assert!(!needs_latin(text), "{text}");
            assert_eq!(to_latin(text), None, "{text}");
        }
        if icu().is_none() {
            return;
        }
        let fold = crate::api::lyrics::matching::folded_plain;
        assert_eq!(fold(&to_latin("Земфира").unwrap()), "zemfira");
        assert_eq!(fold(&to_latin("アド").unwrap()), "ado");
        assert_eq!(fold(&to_latin("愛").unwrap()), "ai");
    }
}
