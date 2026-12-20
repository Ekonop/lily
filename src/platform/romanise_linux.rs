//! Lyrics in Latin letters.
//!
//! Windows reads them with its own ICU and Japanese analyser. Linux has no
//! ICU that is always installed and no analyser Lily may assume, so the
//! scripts are recognised — which is what decides whether Romanisation is
//! offered and which lines only Google can read — while the transliteration
//! itself is left to Google's service, as the abjads already are. Lyrics
//! still show, and a song that only needs Latin letters needs nothing here.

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
/// Indic to Khmer scripts, which read badly, so Google does, as abjads.
const INDIC: [(u32, u32); 2] = [(0x0900, 0x109F), (0x1780, 0x17FF)];

fn within(ranges: &[(u32, u32)], c: char) -> bool {
    ranges
        .iter()
        .any(|&(low, high)| (low..=high).contains(&u32::from(c)))
}

fn transliterable(c: char) -> bool {
    within(&TRANSLITERABLE, c) || within(&HAN, c)
}

/// Whether any line would come out differently, so Romanisation is offered.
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

/// Whether `line` is in a script only Google reads, for when `romanised`
/// left it unread.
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

/// Each line in Latin letters, `""` where already or unreadable.
///
/// Nothing is transliterated on this desktop, so every non-Latin line is
/// left as it is and the online reading Google offers takes it: the empty
/// string is what the caller reads as "not done here".
pub fn romanised(lines: &[String]) -> Vec<String> {
    vec![String::new(); lines.len()]
}

/// Whether `text` holds a letter outside Latin, the only text Any-Latin
/// changes, so callers can skip the work for everything else.
pub fn needs_latin(text: &str) -> bool {
    !text.is_ascii() && text.chars().any(|c| u32::from(c) >= 0x250 && c.is_alphabetic())
}

/// `text` in Latin letters, or `None` where it has nothing to change or the
/// desktop cannot read it.
pub fn to_latin(_text: &str) -> Option<String> {
    None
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
    fn leaves_the_reading_to_google() {
        assert_eq!(read(&["Walking home tonight"]), vec!["".to_owned()]);
        assert_eq!(read(&["そらへ"]), vec!["".to_owned()]);
        assert!(online("على الطريق"));
        assert!(!online("Walking home tonight"));
    }

    #[test]
    fn knows_which_way_text_reads() {
        assert!(right_to_left("שלום"));
        assert!(!right_to_left("Hello"));
        assert!(!right_to_left("♪"));
    }

    #[test]
    fn latin_text_has_nothing_to_change() {
        assert!(!needs_latin("Walking home"));
        assert!(needs_latin("Под дождём"));
        assert_eq!(to_latin("Walking home"), None);
    }
}
