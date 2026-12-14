// fills in censored words like f**k from other agreeing lyrics sites while keeping word timing intact

use super::{Lyrics, matching};

// masks past this many a song stay as they are, so a padded source can't stall a worker
const MAX_MASKS: usize = 200;

// uncensors every source in place against its agreeing peers without mutating donors mid-pass
pub(super) fn uncensor_all(lyrics: &mut [Lyrics]) {
    if lyrics.len() < 2 {
        return;
    }
    let mut tokenized: Vec<Option<censor::Tokenized<'_>>> =
        (0..lyrics.len()).map(|_| None).collect();
    let mut ours = Vec::new();
    let mut scratch = censor::Scratch::default();
    let mut updates = Vec::new();
    for (index, item) in lyrics.iter().enumerate() {
        if let Some(next) = item.try_uncensor_with(lyrics, &mut tokenized, &mut ours, &mut scratch)
        {
            updates.push((index, next));
        }
    }
    drop(tokenized);
    for (i, next) in updates {
        lyrics[i] = next;
    }
}

impl Lyrics {
    // `uncensor_all` for one song against the given donors, for tests elsewhere
    #[cfg(test)]
    pub fn uncensored(&self, donors: &[Lyrics]) -> Self {
        let mut all = Vec::with_capacity(donors.len() + 1);
        all.push(self.clone());
        all.extend_from_slice(donors);
        uncensor_all(&mut all);
        all.swap_remove(0)
    }

    fn try_uncensor_with<'s, 'd>(
        &'s self,
        donors: &'d [Lyrics],
        tokenized: &mut [Option<censor::Tokenized<'d>>],
        ours: &mut Vec<censor::Word<'s>>,
        scratch: &mut censor::Scratch,
    ) -> Option<Self> {
        if !self.refills.is_empty() || !censor::has_fillable_mask(&self.lines, ours) {
            return None;
        }
        let mut reference = None;
        let mut agreeing = Vec::new();
        for (index, donor) in donors.iter().enumerate() {
            if std::ptr::eq(donor, self) || donor.lines == self.lines {
                continue;
            }
            let reference = reference.get_or_insert_with(|| matching::Reference::new(self));
            if !reference.agrees(donor) {
                continue;
            }
            let tokens =
                tokenized[index].get_or_insert_with(|| censor::Tokenized::new(donor, scratch));
            if !tokens.is_empty() {
                agreeing.push(index);
            }
        }
        if agreeing.is_empty() {
            return None;
        }
        let mut result: Option<Lyrics> = None;
        let mut budget = MAX_MASKS;
        for (index, line) in self.lines.iter().enumerate() {
            if budget == 0 {
                break;
            }
            if !line.contains('*') {
                continue;
            }
            let Some(text) = censor::filled(line, &agreeing, tokenized, ours, scratch, &mut budget)
            else {
                continue;
            };
            let target = result.get_or_insert_with(|| self.clone());
            if let Ok(old) = patch_line(&mut target.lines, &mut target.words, index, text) {
                target.refills.insert(index, old);
            }
        }
        let mut result = result?;
        if result.refills.is_empty() {
            return None;
        }
        result.filled = true;
        Some(result)
    }

    // flips refilled lines between filled-in and original censored forms for the live setting toggle
    pub fn filling(&self, on: bool) -> Self {
        if on == self.filled || self.refills.is_empty() {
            return self.clone();
        }
        let mut swapped = self.clone();
        for (&index, alt) in &mut swapped.refills {
            let replacement = std::mem::take(alt);
            *alt = match patch_line(&mut swapped.lines, &mut swapped.words, index, replacement) {
                Ok(old) => old,
                Err(replacement) => replacement,
            };
        }
        swapped.filled = on;
        swapped
    }
}

// swaps one line with same-char-count text, remaps utf-8 word spans, and returns the displaced line
fn patch_line(
    lines: &mut [String],
    words: &mut [Vec<super::Word>],
    index: usize,
    text: String,
) -> Result<String, String> {
    let Some(old) = lines.get(index) else {
        return Err(text);
    };
    if old.len() > usize::from(u16::MAX) || text.len() > usize::from(u16::MAX) {
        return Err(text);
    }
    let both_ascii = old.is_ascii() && text.is_ascii();
    let same_len = if both_ascii {
        old.len() == text.len()
    } else {
        old.chars().count() == text.chars().count()
    };
    if !same_len {
        return Err(text);
    }
    // ascii swaps keep every byte offset, so only non-ascii ones remap word spans
    if !both_ascii
        && let Some(row) = words.get_mut(index)
        && !row.is_empty()
    {
        // the remap walks spans in order, so they must tile the line on char boundaries
        let mut cursor = 0usize;
        for word in row.iter() {
            let lo = usize::from(word.byte_start);
            let hi = usize::from(word.byte_end);
            if lo != cursor || hi < lo || hi > old.len() || !old.is_char_boundary(hi) {
                return Err(text);
            }
            cursor = hi;
        }
        if cursor != old.len() {
            return Err(text);
        }
        let mut chars = text.char_indices();
        let mut next_byte = 0usize;
        for word in row.iter_mut() {
            let count = old[usize::from(word.byte_start)..usize::from(word.byte_end)]
                .chars()
                .count();
            let new_start = next_byte;
            if let Some((idx, ch)) = count.checked_sub(1).and_then(|n| chars.nth(n)) {
                next_byte = idx + ch.len_utf8();
            }
            word.byte_start = new_start as u16;
            word.byte_end = next_byte as u16;
        }
    }
    Ok(std::mem::replace(&mut lines[index], text))
}

mod censor {
    use std::borrow::Cow;

    use super::{Lyrics, matching};

    // reusable folding buffers so comparisons never heap-allocate inside hot loops
    #[derive(Default)]
    pub(super) struct Scratch {
        a: String,
        b: String,
    }

    // one donor's words and their sorted folded keys, so a neighbour's slots are a binary search away
    pub(super) struct Tokenized<'a> {
        words: Vec<Word<'a>>,
        index: Vec<(u64, u32)>,
    }

    impl<'a> Tokenized<'a> {
        pub(super) fn new(lyrics: &'a Lyrics, scratch: &mut Scratch) -> Self {
            let mut words = Vec::with_capacity(lyrics.lines.len() * 4);
            for line in &lyrics.lines {
                push_words(line, &mut words);
            }
            let mut index: Vec<(u64, u32)> = words
                .iter()
                .zip(0u32..)
                .filter(|(word, _)| !word.has_star)
                .map(|(word, at)| (key(word.text, scratch), at))
                .collect();
            index.sort_unstable();
            Self { words, index }
        }

        pub(super) fn is_empty(&self) -> bool {
            self.words.is_empty()
        }

        // flat positions of the words whose folded text hashes to `key`
        fn slots(&self, key: u64) -> impl Iterator<Item = usize> + '_ {
            let from = self.index.partition_point(|&(k, _)| k < key);
            self.index[from..]
                .iter()
                .take_while(move |&&(k, _)| k == key)
                .map(|&(_, at)| at as usize)
        }
    }

    // slice of a line tokenised once, folded only when compared
    pub(super) struct Word<'a> {
        text: &'a str,
        start: usize,
        len: usize,
        has_star: bool,
        is_mask: bool,
        first: bool,
        last: bool,
    }

    impl<'a> Word<'a> {
        fn new(text: &'a str, start: usize) -> Self {
            let len = if text.is_ascii() {
                text.len()
            } else {
                text.chars().count()
            };
            let has_star = text.contains('*');
            Self {
                text,
                start,
                len,
                has_star,
                is_mask: len > 1 && has_star,
                first: false,
                last: false,
            }
        }
    }

    // splits a line on whitespace into out, trimming outer punctuation while keeping asterisks
    fn push_words<'a>(line: &'a str, out: &mut Vec<Word<'a>>) {
        let base = line.as_ptr().addr();
        let from = out.len();
        for token in line.split_whitespace() {
            let trimmed = token.trim_matches(|c: char| !is_kept(c));
            if trimmed.is_empty() {
                continue;
            }
            let start = trimmed.as_ptr().addr() - base;
            out.push(Word::new(trimmed, start));
        }
        if let Some(first) = out[from..].first_mut() {
            first.first = true;
        }
        if let Some(last) = out[from..].last_mut() {
            last.last = true;
        }
    }

    // checks whether any line holds a mask next to at least one unmasked neighbour
    pub(super) fn has_fillable_mask<'a>(lines: &'a [String], ours: &mut Vec<Word<'a>>) -> bool {
        for line in lines {
            if !line.contains('*') {
                continue;
            }
            ours.clear();
            push_words(line, ours);
            for (index, word) in ours.iter().enumerate() {
                if !word.is_mask {
                    continue;
                }
                let left_unmasked = index > 0 && !ours[index - 1].is_mask;
                let right_unmasked = ours.get(index + 1).is_some_and(|next| !next.is_mask);
                if left_unmasked || right_unmasked {
                    return true;
                }
            }
        }
        false
    }

    // returns the line with every agreed mask filled in, or none if nothing changed
    pub(super) fn filled<'s, 'd>(
        line: &'s str,
        agreeing: &[usize],
        tokenized: &[Option<Tokenized<'d>>],
        ours: &mut Vec<Word<'s>>,
        scratch: &mut Scratch,
        budget: &mut usize,
    ) -> Option<String> {
        ours.clear();
        push_words(line, ours);
        let mut text = String::new();
        let mut copied = 0usize;
        let mut line_shouts = None;
        for (index, mask) in ours.iter().enumerate() {
            if !mask.is_mask {
                continue;
            }
            if *budget == 0 {
                break;
            }
            *budget -= 1;
            let Some(replacement) = fill(index, ours, agreeing, tokenized, scratch) else {
                continue;
            };
            // an all-caps mask or line wants its filled letters in capitals too
            let upper = shouts(mask.text) || *line_shouts.get_or_insert_with(|| shouts(line));
            if copied == 0 {
                text.reserve(line.len());
            }
            text.push_str(&line[copied..mask.start]);
            for (mc, rc) in mask.text.chars().zip(replacement.chars()) {
                text.push(match mc {
                    '*' if upper => upper_char(rc),
                    '*' => rc,
                    mc => mc,
                });
            }
            copied = mask.start + mask.text.len();
        }
        if copied == 0 {
            return None;
        }
        text.push_str(&line[copied..]);
        Some(text)
    }

    // finds the single unanimous word every agreeing donor puts in this mask's slot
    fn fill<'d>(
        index: usize,
        ours: &[Word<'_>],
        agreeing: &[usize],
        tokenized: &[Option<Tokenized<'d>>],
        scratch: &mut Scratch,
    ) -> Option<&'d str> {
        let before = index.checked_sub(1).map(|i| &ours[i]);
        let after = ours.get(index + 1);
        // anchor on an unmasked neighbour so lines of pure masks stay untouched
        let (anchor, from_left) = match (before, after) {
            (Some(word), _) if !word.is_mask => (word, true),
            (_, Some(word)) if !word.is_mask => (word, false),
            _ => return None,
        };
        let anchor = key(anchor.text, scratch);
        let mask = &ours[index];
        let mut found: Option<&'d str> = None;
        for &donor_idx in agreeing {
            let Some(donor) = tokenized[donor_idx].as_ref() else {
                continue;
            };
            let words = &donor.words;
            for slot in donor.slots(anchor) {
                let edge = if from_left {
                    words[slot].last
                } else {
                    words[slot].first
                };
                if edge {
                    continue;
                }
                let at = if from_left { slot + 1 } else { slot - 1 };
                let candidate = &words[at];
                if !fits(mask, candidate, scratch) {
                    continue;
                }
                let left = before.map_or(candidate.first, |prev| {
                    !candidate.first && same(prev, &words[at - 1], scratch)
                });
                let right = after.map_or(candidate.last, |next| {
                    !candidate.last && same(next, &words[at + 1], scratch)
                });
                if !left || !right {
                    continue;
                }
                if let Some(kept) = found
                    && !same_text(kept, candidate.text, scratch)
                {
                    return None;
                }
                found = Some(candidate.text);
            }
        }
        found
    }

    // two or more capitals and no lower case, as "F**K" or "WHAT THE ****"
    fn shouts(text: &str) -> bool {
        let mut capitals = 0usize;
        for c in text.chars() {
            if c.is_lowercase() {
                return false;
            }
            capitals += usize::from(c.is_uppercase());
        }
        capitals > 1
    }

    // skips capitals that grow, like ß to SS, as the timing remap needs the char count kept
    fn upper_char(c: char) -> char {
        let mut upper = c.to_uppercase();
        match (upper.next(), upper.next()) {
            (Some(u), None) => u,
            _ => c,
        }
    }

    fn is_kept(c: char) -> bool {
        c.is_alphanumeric() || c == '*'
    }

    // checks same char count, alphabetic chars for asterisks, and folded equality for revealed chars
    fn fits(mask: &Word<'_>, word: &Word<'_>, scratch: &mut Scratch) -> bool {
        if word.len != mask.len || word.has_star {
            return false;
        }
        if mask.text.is_ascii() && word.text.is_ascii() {
            return mask.text.bytes().zip(word.text.bytes()).all(|(m, w)| {
                if m == b'*' {
                    w.is_ascii_alphabetic()
                } else {
                    m.eq_ignore_ascii_case(&w)
                }
            });
        }
        mask.text.chars().zip(word.text.chars()).all(|(m, w)| {
            if m == '*' {
                w.is_alphabetic()
            } else if m == w {
                true
            } else if m.is_ascii() && w.is_ascii() {
                m.eq_ignore_ascii_case(&w)
            } else {
                fold_char_into(m, &mut scratch.a);
                fold_char_into(w, &mut scratch.b);
                scratch.a == scratch.b
            }
        })
    }

    fn same(ours: &Word<'_>, theirs: &Word<'_>, scratch: &mut Scratch) -> bool {
        if ours.is_mask {
            fits(ours, theirs, scratch)
        } else {
            same_text(ours.text, theirs.text, scratch)
        }
    }

    fn same_text(a: &str, b: &str, scratch: &mut Scratch) -> bool {
        if a.is_ascii() && b.is_ascii() {
            return a.eq_ignore_ascii_case(b);
        }
        fold_into(a, &mut scratch.a);
        fold_into(b, &mut scratch.b);
        scratch.a == scratch.b
    }

    // FNV-1a over the folded text, so words that `same_text` matches share a key
    fn key(text: &str, scratch: &mut Scratch) -> u64 {
        let bytes = if text.is_ascii() {
            text.as_bytes()
        } else {
            fold_into(text, &mut scratch.a);
            scratch.a.as_bytes()
        };
        bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &b| {
            (hash ^ u64::from(b.to_ascii_lowercase())).wrapping_mul(0x0100_0000_01b3)
        })
    }

    fn fold_char_into(c: char, out: &mut String) {
        let mut buf = [0u8; 4];
        fold_into(c.encode_utf8(&mut buf), out);
    }

    // matching's fold plus Simplified Chinese, as its lyrics comparisons use
    fn fold_into(text: &str, out: &mut String) {
        matching::fold_into(text, out);
        if !out.is_ascii()
            && let Cow::Owned(simple) = matching::simplified(out)
        {
            *out = simple;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{super::Word, *};

    // shared lines so donor lyrics agree with the song as a whole
    const REST: [&str; 3] = [
        "Never gonna stop it now",
        "Running through the night again",
        "Holding on until the end",
    ];

    fn lyrics(first: &str) -> Lyrics {
        let mut lines = Vec::with_capacity(1 + REST.len());
        lines.push(first.to_owned());
        lines.extend(REST.into_iter().map(str::to_owned));
        Lyrics {
            lines,
            ..Lyrics::default()
        }
    }

    fn filled(line: &str, donors: &[&str]) -> String {
        let donors: Vec<Lyrics> = donors.iter().map(|&d| lyrics(d)).collect();
        lyrics(line).uncensored(&donors).lines[0].clone()
    }

    fn timed_words(line: &str, parts: &[(&str, f32, f32)]) -> Vec<Word> {
        let mut offset = 0usize;
        let mut out = Vec::with_capacity(parts.len());
        for &(piece, start, end) in parts {
            let next = offset + piece.len();
            assert_eq!(&line[offset..next], piece);
            out.push(Word {
                byte_start: offset as u16,
                byte_end: next as u16,
                start,
                end,
            });
            offset = next;
        }
        assert_eq!(offset, line.len());
        out
    }

    fn word_texts<'a>(line: &'a str, words: &[Word]) -> Vec<&'a str> {
        words.iter().map(|w| w.text(line)).collect()
    }

    #[test]
    fn fills_masks_that_fit_between_agreeing_neighbours() {
        assert_eq!(
            filled(
                "I don't give a f**k about it",
                &["I don't give a fuck about it"],
            ),
            "I don't give a fuck about it"
        );
        assert_eq!(
            filled("What the **** is this?", &["what the hell is this"]),
            "What the hell is this?"
        );
        assert_eq!(
            filled("Shut up, b***h, and go", &["Shut up, bitch, and go"]),
            "Shut up, bitch, and go"
        );
        assert_eq!(
            filled("Damn, that's s**t", &["Damn, that's shit"]),
            "Damn, that's shit"
        );
        assert_eq!(
            filled("F**k this s**t", &["fuck this shit"]),
            "Fuck this shit"
        );
        assert_eq!(filled("(F**k) you", &["Fuck you"]), "(Fuck) you");
        assert_eq!(filled("Das C*fé dort", &["das cafe dort"]), "Das Café dort");
    }

    #[test]
    fn leaves_masks_nothing_vouches_for() {
        assert_eq!(
            filled("What the ***** you did", &["What the hell you did"]),
            "What the ***** you did"
        );
        assert_eq!(
            filled("That's s**t to me", &["That's fuck to me"]),
            "That's s**t to me"
        );
        assert_eq!(
            filled("What the f**k you did", &["What the fuck they did"]),
            "What the f**k you did"
        );
        assert_eq!(
            filled("What the f**k you did", &["What the f**k you did"]),
            "What the f**k you did"
        );
        assert_eq!(filled("****", &["fuck"]), "****");
        assert_eq!(filled("**** ****", &["fuck that"]), "**** ****");
        assert_eq!(
            filled(
                "What the **** is this",
                &["What the hell is this", "What the heck is this"],
            ),
            "What the **** is this"
        );
        assert_eq!(
            filled("Look at * here", &["Look at a here"]),
            "Look at * here"
        );
        assert_eq!(
            filled("What the f**k you did", &["What the f12k you did"]),
            "What the f**k you did"
        );
        assert_eq!(
            filled("Ich bin m**e heute", &["Ich bin m²de heute"]),
            "Ich bin m**e heute"
        );
    }

    #[test]
    fn leaves_lyrics_of_another_song_alone() {
        let other = Lyrics {
            lines: vec![
                "What the hell you did".into(),
                "Something else entirely here".into(),
                "Nothing alike at all".into(),
                "Not one line shared".into(),
            ],
            ..Lyrics::default()
        };
        assert_eq!(
            lyrics("What the **** you did").uncensored(&[other]).lines[0],
            "What the **** you did"
        );
    }

    #[test]
    fn keeps_every_words_timing_and_swaps_back() {
        let line = "Look what the f**k you did";
        let words = timed_words(
            line,
            &[
                ("Look ", 1.0, 1.3),
                ("what ", 1.3, 1.6),
                ("the ", 1.6, 1.8),
                ("f**", 1.8, 2.0),
                ("k ", 2.0, 2.2),
                ("you ", 2.2, 2.5),
                ("did", 2.5, 3.0),
            ],
        );
        let mut censored = lyrics(line);
        censored.starts = vec![1.0, 4.0, 7.0, 10.0];
        censored.words = vec![words.clone(), Vec::new(), Vec::new(), Vec::new()];

        let filled = censored.uncensored(&[lyrics("Look what the fuck you did")]);
        assert_eq!(filled.lines[0], "Look what the fuck you did");
        assert_eq!(
            word_texts(&filled.lines[0], &filled.words[0]),
            vec!["Look ", "what ", "the ", "fuc", "k ", "you ", "did"]
        );
        let filled_times: Vec<(f32, f32)> =
            filled.words[0].iter().map(|w| (w.start, w.end)).collect();
        let orig_times: Vec<(f32, f32)> = words.iter().map(|w| (w.start, w.end)).collect();
        assert_eq!(filled_times, orig_times);
        assert_eq!(filled.starts, censored.starts);
        assert!(filled.filled);
        assert_eq!(filled.refills, BTreeMap::from([(0, line.to_owned())]));

        let back = filled.filling(false);
        assert!(!back.filled);
        assert_eq!(back.lines, censored.lines);
        assert_eq!(back.words, censored.words);
        assert_eq!(back.filling(true), filled);
        assert_eq!(censored.filling(false), censored);
        assert_eq!(filled.filling(true), filled);
    }

    #[test]
    fn skips_words_that_dont_spell_the_line() {
        // a multi-byte fill shifts spans, so they must tile the line to be remapped
        let line = "Ich bin m**e heute";
        let donor = [lyrics("Ich bin müde heute")];
        let word = |byte_start, byte_end| Word {
            byte_start,
            byte_end,
            start: 1.0,
            end: 2.0,
        };
        let with_words = |row: Vec<Word>| {
            let mut timed = lyrics(line);
            timed.starts = vec![1.0, 4.0, 7.0, 10.0];
            timed.words = vec![row, Vec::new(), Vec::new(), Vec::new()];
            timed
        };
        for row in [
            vec![word(0, 10)],
            vec![word(0, 4), word(5, 18)],
            vec![word(0, 5), word(4, 18)],
            vec![word(0, 30)],
        ] {
            let timed = with_words(row);
            assert_eq!(timed.uncensored(&donor), timed);
        }

        // an ascii fill keeps every byte offset, so even gapped spans stay right
        let ascii = "Look what the f**k you did";
        let mut gapped = lyrics(ascii);
        gapped.starts = vec![1.0, 4.0, 7.0, 10.0];
        gapped.words = vec![
            vec![word(0, 4), word(5, 26)],
            Vec::new(),
            Vec::new(),
            Vec::new(),
        ];
        let filled = gapped.uncensored(&[lyrics("Look what the fuck you did")]);
        assert_eq!(filled.lines[0], "Look what the fuck you did");
        assert_eq!(filled.words, gapped.words);
    }

    #[test]
    fn follows_the_case_and_script_around_each_mask() {
        assert_eq!(filled("F**K this up", &["fuck this up"]), "FUCK this up");
        assert_eq!(
            filled("WHAT THE **** IS THIS", &["what the hell is this"]),
            "WHAT THE HELL IS THIS"
        );
        assert_eq!(filled("F*** this up", &["fuck this up"]), "Fuck this up");
        // emoji glued to a mask stays put while the word fills
        assert_eq!(filled("Oh f**k😂 me", &["Oh fuck me"]), "Oh fuck😂 me");
        // a donor's decomposed accent still vouches for a composed one, and one in the mask stays
        assert_eq!(
            filled("Das c*fé dort", &["Das cafe\u{301} dort"]),
            "Das café dort"
        );
        assert_eq!(
            filled("Das c*fe\u{301} dort", &["Das cafe\u{301} dort"]),
            "Das cafe\u{301} dort"
        );
    }

    #[test]
    fn survives_saving_with_both_forms() {
        let filled = lyrics("What the **** is this").uncensored(&[lyrics("What the hell is this")]);
        assert!(filled.within_limits());
        let json = serde_json::to_string(&filled).unwrap();
        assert_eq!(serde_json::from_str::<Lyrics>(&json).unwrap(), filled);

        let toggled_off = filled.filling(false);
        assert!(toggled_off.within_limits());
        let off_json = serde_json::to_string(&toggled_off).unwrap();
        assert_eq!(
            serde_json::from_str::<Lyrics>(&off_json).unwrap(),
            toggled_off
        );
    }

    #[test]
    fn remaps_multibyte_utf8_word_spans_both_ways() {
        let line = "Ich bin m**e heute schön";
        let words = timed_words(
            line,
            &[
                ("Ich ", 0.0, 0.4),
                ("bin ", 0.4, 0.8),
                ("m*", 0.8, 1.1),
                ("*e ", 1.1, 1.5),
                ("heute ", 1.5, 2.0),
                ("schön", 2.0, 2.5),
            ],
        );
        let mut censored = lyrics(line);
        censored.starts = vec![0.0, 3.0, 6.0, 9.0];
        censored.words = vec![words.clone(), Vec::new(), Vec::new(), Vec::new()];

        let filled = censored.uncensored(&[lyrics("Ich bin müde heute schön")]);
        assert_eq!(filled.lines[0], "Ich bin müde heute schön");
        assert_eq!(filled.lines[0].len(), line.len() + 1);
        assert_eq!(
            word_texts(&filled.lines[0], &filled.words[0]),
            vec!["Ich ", "bin ", "mü", "de ", "heute ", "schön"]
        );
        // every timed span after the multi-byte refill shifts right by one byte
        assert_eq!(
            (filled.words[0][4].byte_start, filled.words[0][4].byte_end),
            (14, 20)
        );
        assert_eq!(
            (filled.words[0][5].byte_start, filled.words[0][5].byte_end),
            (20, 26)
        );
        let filled_times: Vec<(f32, f32)> =
            filled.words[0].iter().map(|w| (w.start, w.end)).collect();
        let orig_times: Vec<(f32, f32)> = words.iter().map(|w| (w.start, w.end)).collect();
        assert_eq!(filled_times, orig_times);

        let back = filled.filling(false);
        assert_eq!(back.lines, censored.lines);
        assert_eq!(back.words, censored.words);
        assert_eq!(
            word_texts(&back.lines[0], &back.words[0]),
            vec!["Ich ", "bin ", "m*", "*e ", "heute ", "schön"]
        );
        assert_eq!(back.filling(true), filled);
    }

    #[test]
    fn uncensor_all_fills_peers_and_respects_unanimity() {
        let mut complementary = vec![
            Lyrics {
                lines: vec![
                    "What the **** is this".into(),
                    "Never gonna stop it now".into(),
                    "Running through the night again".into(),
                    "Holding on until the end".into(),
                ],
                ..Lyrics::default()
            },
            Lyrics {
                lines: vec![
                    "What the hell is this".into(),
                    "Never gonna s**p it now".into(),
                    "Running through the night again".into(),
                    "Holding on until the end".into(),
                ],
                ..Lyrics::default()
            },
        ];
        uncensor_all(&mut complementary);
        assert_eq!(complementary[0].lines[0], "What the hell is this");
        assert!(complementary[0].filled);
        assert_eq!(complementary[1].lines[1], "Never gonna stop it now");
        assert!(complementary[1].filled);

        let mut conflicted = vec![
            lyrics("What the **** is this"),
            lyrics("What the hell is this"),
            lyrics("What the heck is this"),
        ];
        uncensor_all(&mut conflicted);
        assert_eq!(conflicted[0].lines[0], "What the **** is this");
        assert!(!conflicted[0].filled);
    }

    #[test]
    fn patch_guards_corrupt_refills_and_u16_limit() {
        let out_of_range = Lyrics {
            lines: vec!["What the hell is this".into()],
            refills: BTreeMap::from([(99, "What the **** is this".into())]),
            filled: true,
            ..Lyrics::default()
        };
        let toggled = out_of_range.filling(false);
        assert_eq!(toggled.lines, out_of_range.lines);

        let wrong_len = Lyrics {
            lines: vec!["What the hell is this".into()],
            refills: BTreeMap::from([(0, "short".into())]),
            filled: true,
            ..Lyrics::default()
        };
        assert_eq!(wrong_len.filling(false).lines[0], "What the hell is this");

        // 35000 two-byte chars exceed u16::MAX bytes despite matching the ascii char count
        let over_u16 = Lyrics {
            lines: vec!["a".repeat(35_000)],
            refills: BTreeMap::from([(0, "ü".repeat(35_000))]),
            filled: true,
            ..Lyrics::default()
        };
        assert_eq!(over_u16.filling(false).lines[0].len(), 35_000);

        let bad_boundary = Lyrics {
            lines: vec!["müde".into()],
            words: vec![vec![
                Word {
                    byte_start: 0,
                    byte_end: 2,
                    start: 0.0,
                    end: 0.5,
                },
                Word {
                    byte_start: 2,
                    byte_end: 5,
                    start: 0.5,
                    end: 1.0,
                },
            ]],
            refills: BTreeMap::from([(0, "m**e".into())]),
            filled: true,
            ..Lyrics::default()
        };
        assert_eq!(bad_boundary.filling(false).lines[0], "müde");
    }
}
