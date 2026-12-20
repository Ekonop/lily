//! Narrowing rows by a search across case, accents, width, Chinese form and script.

use std::{
    cell::Cell,
    collections::HashMap,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::{
    api::lyrics::matching,
    app::App,
    platform::romanise::{needs_latin, to_latin},
};

// so fast typing bails out of a long list quickly
const CANCEL_STRIDE: usize = 64;

/// A multi-word search, with its Latin reading for hits across scripts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowQuery {
    words: Vec<String>,
    latin: Option<Vec<String>>,
}

impl RowQuery {
    /// `None` when `text` is blank.
    pub fn new(text: &str) -> Option<Self> {
        let plain = matching::folded(text);
        let words: Vec<String> = plain.split_whitespace().map(str::to_owned).collect();
        if words.is_empty() {
            return None;
        }
        let latin = Self::latin(text, &plain).and_then(|latin| {
            let words: Vec<String> = latin.split_whitespace().map(str::to_owned).collect();
            (!words.is_empty()).then_some(words)
        });
        Some(Self { words, latin })
    }

    /// A row's folded text, with its Latin reading after it where that differs.
    pub fn key(text: &str) -> String {
        let mut plain = matching::folded(text);
        if let Some(latin) = Self::latin(text, &plain) {
            plain.reserve(1 + latin.len());
            plain.push('\n');
            plain.push_str(&latin);
        }
        plain
    }

    /// Every word anywhere in the key, or every Latinised word at a word's start,
    /// as a short reading would otherwise hit inside unrelated words.
    pub fn matches(&self, key: &str) -> bool {
        self.words.iter().all(|word| key.contains(word.as_str()))
            || self
                .latin
                .as_ref()
                .is_some_and(|latin| latin.iter().all(|word| Self::starts_word(word, key)))
    }

    /// Extending every word can only remove matches. A new or changed Latin
    /// reading can introduce hits even when the original script was extended.
    fn narrows(&self, previous: &Self) -> bool {
        fn extends(new: &[String], old: &[String]) -> bool {
            new.len() >= old.len() && new.iter().zip(old).all(|(a, b)| a.starts_with(b.as_str()))
        }

        extends(&self.words, &previous.words)
            && self.latin.as_ref().is_none_or(|latin| {
                previous
                    .latin
                    .as_ref()
                    .is_some_and(|old| extends(latin, old))
            })
    }

    fn starts_word(word: &str, key: &str) -> bool {
        if word.is_empty() {
            return false;
        }
        let mut start = 0;
        while let Some(offset) = key[start..].find(word) {
            let pos = start + offset;
            if pos == 0
                || !key[..pos]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_alphanumeric)
            {
                return true;
            }
            let step = key[pos..].chars().next().map_or(1, char::len_utf8);
            start = pos + step;
        }
        false
    }

    // Any-Latin reads the raw text, so Japanese dakuten survive before folding.
    fn latin(text: &str, plain: &str) -> Option<String> {
        let raw = to_latin(text)?;
        let folded = matching::folded_plain(&raw);
        (folded != plain).then_some(folded)
    }
}

/// Moves a filter's generation on, so a result still on its way is dropped.
pub fn next_gen(generation: &Cell<u64>) -> u64 {
    let next = generation.get().wrapping_add(1);
    generation.set(next);
    next
}

/// Search keys for `texts`, one each.
pub fn keys_for(texts: &[String]) -> Vec<String> {
    texts.iter().map(|text| RowQuery::key(text)).collect()
}

/// Indices of the keys `query` matches, or every one without a query.
pub fn filter_indices(keys: &[String], query: Option<&RowQuery>) -> Vec<usize> {
    let Some(query) = query else {
        return (0..keys.len()).collect();
    };
    keys.iter()
        .enumerate()
        .filter(|(_, key)| query.matches(key))
        .map(|(i, _)| i)
        .collect()
}

impl App {
    /// `texts`' keys, built here unless one needs ICU, which the UI thread must not run.
    pub(in crate::app) fn row_keys(
        self: &Rc<Self>,
        texts: Vec<String>,
        done: impl FnOnce(&Rc<Self>, Option<Vec<String>>) + 'static,
    ) {
        if !texts.iter().any(|text| needs_latin(text)) {
            return done(self, Some(keys_for(&texts)));
        }
        let work = self.rt.spawn_blocking(move || keys_for(&texts));
        self.spawn(work, move |app, keys| done(app, keys.ok()));
    }

    /// `text` parsed here unless it needs ICU; a panicked parse leaves the rows as they are.
    pub(in crate::app) fn row_query(
        self: &Rc<Self>,
        text: &str,
        done: impl FnOnce(&Rc<Self>, Option<RowQuery>) + 'static,
    ) {
        if !needs_latin(text) {
            return done(self, RowQuery::new(text));
        }
        let text = text.to_owned();
        let work = self.rt.spawn_blocking(move || RowQuery::new(&text));
        self.spawn(work, move |app, query| {
            if let Ok(query) = query {
                done(app, query);
            }
        });
    }
}

/// Share the page's immutable row texts and the lookup table's folded keys.
/// A keystroke on the same page usually compares one pointer per section.
struct SearchSection {
    texts: Arc<[String]>,
    keys: Vec<Arc<str>>,
    matches: Option<Vec<usize>>,
}

#[derive(Default)]
pub struct RowSearchCache {
    keys: HashMap<String, Arc<str>>,
    sections: Vec<SearchSection>,
    previous: Option<RowQuery>,
}

impl RowSearchCache {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Adopts equal inputs' Arcs, so later calls take the pointer check.
    fn matches_inputs(&mut self, inputs: &[Arc<[String]>]) -> bool {
        self.sections.len() == inputs.len()
            && self
                .sections
                .iter_mut()
                .zip(inputs)
                .all(|(section, texts)| {
                    if Arc::ptr_eq(&section.texts, texts) {
                        return true;
                    }
                    let equal = section.texts.as_ref() == texts.as_ref();
                    if equal {
                        section.texts = Arc::clone(texts);
                    }
                    equal
                })
    }

    /// Keep folds across continuation batches and cancelled searches, discarding
    /// rows no longer on the page once a new snapshot is complete.
    fn rebuild(
        &mut self,
        inputs: &[Arc<[String]>],
        generation: &AtomicU64,
        expected_gen: u64,
    ) -> Option<()> {
        let mut kept: HashMap<String, Arc<str>> =
            HashMap::with_capacity(inputs.iter().map(|rows| rows.len()).sum());
        let mut sections = Vec::with_capacity(inputs.len());
        let mut checked = 0usize;
        for texts in inputs {
            let mut keys = Vec::with_capacity(texts.len());
            for text in texts.iter() {
                if checked.is_multiple_of(CANCEL_STRIDE)
                    && generation.load(Ordering::Acquire) != expected_gen
                {
                    self.keys.extend(kept);
                    return None;
                }
                checked += 1;
                if let Some(key) = kept.get(text) {
                    keys.push(Arc::clone(key));
                } else {
                    let (raw, key) = self
                        .keys
                        .remove_entry(text)
                        .unwrap_or_else(|| (text.clone(), Arc::from(RowQuery::key(text))));
                    keys.push(Arc::clone(&key));
                    kept.insert(raw, key);
                }
            }
            sections.push(SearchSection {
                texts: Arc::clone(texts),
                keys,
                matches: None,
            });
        }
        self.keys = kept;
        self.sections = sections;
        self.previous = None;
        Some(())
    }
}

/// Each section's matching rows, or `None` once `generation` moves on.
pub fn filter_sections(
    cache: &mut RowSearchCache,
    query: &RowQuery,
    inputs: &[Arc<[String]>],
    generation: &AtomicU64,
    expected_gen: u64,
) -> Option<Vec<Vec<usize>>> {
    if generation.load(Ordering::Acquire) != expected_gen {
        return None;
    }
    if !cache.matches_inputs(inputs) {
        cache.rebuild(inputs, generation, expected_gen)?;
    }
    let narrow = cache
        .previous
        .as_ref()
        .is_some_and(|old| query.narrows(old));
    let mut out = Vec::with_capacity(inputs.len());
    let mut checked = 0usize;
    for section in &cache.sections {
        let mut matched = Vec::new();
        let candidates = section.matches.as_ref().filter(|_| narrow);
        let count = candidates.map_or(section.keys.len(), Vec::len);
        for slot in 0..count {
            if checked.is_multiple_of(CANCEL_STRIDE)
                && generation.load(Ordering::Acquire) != expected_gen
            {
                return None;
            }
            checked += 1;
            let index = candidates.map_or(slot, |indices| indices[slot]);
            if query.matches(&section.keys[index]) {
                matched.push(index);
            }
        }
        out.push(matched);
    }
    if generation.load(Ordering::Acquire) != expected_gen {
        return None;
    }
    // Commit only complete results. A cancelled scan must never narrow the next one.
    for (section, matches) in cache.sections.iter_mut().zip(&out) {
        // A broad query hardly saves any checks. Keep only sparse candidate
        // lists, so a one-letter search needn't duplicate a whole playlist.
        if matches.len() <= section.keys.len() / 2 {
            section
                .matches
                .get_or_insert_with(Vec::new)
                .clone_from(matches);
        } else {
            section.matches = None;
        }
    }
    cache.previous = Some(query.clone());
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finds(query: &str, text: &str) -> bool {
        let query = RowQuery::new(query).expect("non-blank query");
        query.matches(&RowQuery::key(text))
    }

    // Asserts Windows' own behaviour (collation, Win32 error codes, file
    // sharing, drive letters or the bundled Win32 sort keys); off Windows the
    // behaviour under it does not exist to assert.
    #[cfg(windows)]
    #[test]
    fn row_query_ignores_case_accents_width_chinese_and_field_order() {
        assert!(finds("beyonce", "BEYONCÉ"));
        assert!(finds("abc", "ＡＢＣ"), "full width");
        assert!(finds("周杰倫", "周杰伦"), "Traditional finds Simplified");
        assert!(
            finds("night drive", "Drive\nPond\nNight Songs"),
            "each word anywhere in the row"
        );
        assert!(!finds("night drive", "Drive\nPond\nDay Songs"));
        assert!(RowQuery::new("  ").is_none());
        assert!(RowQuery::new("").is_none());
        assert!(RowQuery::new("\t\n").is_none());
    }

    #[test]
    fn row_query_matches_across_scripts_with_word_start_guards() {
        if to_latin("Земфира").is_none() {
            return;
        }
        assert!(finds("zemfira", "Земфира"), "row read in Latin");
        assert!(finds("Земфира", "Zemfira"), "query read in Latin");
        assert!(finds("ado", "アド"));
        assert!(
            finds("アド", "Usseewa\nAdo"),
            "query read in Latin at word start"
        );
        assert!(finds("Земф", "Zemfira"));
        assert!(finds("愛", "Ai Higuchi"));
        assert!(
            !finds("あ", "Rain"),
            "single kana read as a must not match mid-word"
        );
        assert!(!finds("愛", "Rain"));
        assert!(!finds("愛", "Daisy"));
        assert!(!finds("アド", "Shadow"));
    }

    #[test]
    fn filter_indices_keeps_every_row_without_a_query() {
        let keys = keys_for(&["Chill Mix".to_owned(), "Gym\nIn Workout".to_owned()]);
        assert_eq!(filter_indices(&keys, None), [0, 1]);
        assert_eq!(filter_indices(&keys, RowQuery::new("gym").as_ref()), [1]);
        assert!(filter_indices(&keys, RowQuery::new("jazz").as_ref()).is_empty());
    }

    #[test]
    fn starts_word_checks_alphanumeric_boundaries() {
        assert!(RowQuery::starts_word("ai", "ai higuchi"));
        assert!(RowQuery::starts_word("ado", "usseewa\nado"));
        assert!(RowQuery::starts_word("a-a", "ba-a-a"));
        assert!(!RowQuery::starts_word("ai", "rain"));
        assert!(!RowQuery::starts_word("ai", "2ai"));
        assert!(!RowQuery::starts_word("", "anything"));
    }

    #[test]
    fn typing_backspacing_and_changed_readings_agree_with_full_scans() {
        let generation = AtomicU64::new(2);
        let mut cache = RowSearchCache::default();
        let inputs: [Arc<[String]>; 2] = [
            Arc::from(["Night Drive".into(), "Day Drive".into(), "Knight".into()]),
            Arc::from(["Raindrop".into(), "Ado".into(), "Zemfira".into()]),
        ];
        let check = |cache: &mut RowSearchCache, query: RowQuery| {
            let expected: Vec<_> = inputs
                .iter()
                .map(|rows| filter_indices(&keys_for(rows), Some(&query)))
                .collect();
            assert_eq!(
                filter_sections(cache, &query, &inputs, &generation, 2),
                Some(expected)
            );
        };
        for text in [
            "n",
            "ni",
            "nig",
            "night",
            "night dr",
            "night dry",
            "night",
            "d",
            "day",
        ] {
            check(&mut cache, RowQuery::new(text).unwrap());
        }
        assert_eq!(cache.sections[0].matches.as_deref(), Some([1].as_slice()));
        check(&mut cache, RowQuery::new("i").unwrap());
        assert!(cache.sections[0].matches.is_none(), "all rows match");
        check(&mut cache, RowQuery::new("day").unwrap());
        assert!(Arc::ptr_eq(&inputs[0], &cache.sections[0].texts));
        assert!(Arc::ptr_eq(
            &cache.keys["Night Drive"],
            &cache.sections[0].keys[0]
        ));

        // Synthetic readings avoid depending on the installed ICU transliterator.
        let reading = |word: &str, latin: &str| RowQuery {
            words: vec![word.into()],
            latin: Some(vec![latin.into()]),
        };
        check(&mut cache, reading("daya", "a"));
        check(&mut cache, reading("dayab", "ad"));
        check(&mut cache, reading("dayabc", "zem"));
        let old = cache.previous.clone();
        let stale = RowQuery::new("missing").unwrap();
        assert!(filter_sections(&mut cache, &stale, &inputs, &generation, 1).is_none());
        assert_eq!(cache.previous, old);
        check(&mut cache, reading("dayabcd", "zemf"));
    }

    #[test]
    fn narrowing_requires_every_old_word_and_latin_prefix() {
        let query = |q| RowQuery::new(q).unwrap();
        assert!(query("night drive").narrows(&query("night dr")));
        assert!(!query("night").narrows(&query("night dr")));
        assert!(!query("night star").narrows(&query("night dr")));
        let mut extended = query("night drive");
        extended.latin = Some(vec!["drive".into()]);
        assert!(!extended.narrows(&query("night dr")));
        let mut old = query("night dr");
        old.latin = Some(vec!["dr".into()]);
        assert!(extended.narrows(&old));
        old.latin = Some(vec!["ri".into()]);
        assert!(!extended.narrows(&old), "Latin matches have to start words");
    }

    #[test]
    #[ignore = "manual timing of a warm page find as the query grows"]
    fn benchmark_find_keystrokes() {
        use std::{hint::black_box, time::Instant};

        let inputs: [Arc<[String]>; 1] = [(0..5_000)
            .map(|i| {
                let name = match i % 100 {
                    0 => "Sunday Rain",
                    1..=3 => "Sunset",
                    4..=14 => "Summer",
                    _ => "Evening",
                };
                format!("{name} {i}\nArtist {}\nCollection {}", i % 192, i % 600)
            })
            .collect()];
        let queries =
            ["s", "su", "sun", "sund", "sunda", "sunday"].map(|s| RowQuery::new(s).unwrap());
        let generation = AtomicU64::new(1);
        let mut cache = RowSearchCache::default();
        let raw = inputs[0].to_vec();
        let keys = keys_for(&raw);
        // The former warm path compared all raw strings and searched every
        // folded key. Leave cancellation checks out of this baseline.
        let full = |q| {
            assert_eq!(black_box(raw.as_slice()), inputs[0].as_ref());
            vec![filter_indices(&keys, Some(q))]
        };
        let mut incremental = |q| filter_sections(&mut cache, q, &inputs, &generation, 1).unwrap();
        for q in &queries {
            assert_eq!(full(q), incremental(q));
        }
        let mut trials = [[0u128; 2]; 9];
        for (trial, times) in trials.iter_mut().enumerate() {
            for mode in [trial % 2, 1 - trial % 2] {
                let start = Instant::now();
                for q in &queries {
                    black_box(if mode == 0 { full(q) } else { incremental(q) });
                }
                times[mode] = start.elapsed().as_nanos();
            }
        }
        let median = |mode: usize| {
            let mut samples = trials.map(|times| times[mode]);
            samples.sort_unstable();
            samples[4]
        };
        eprintln!(
            "5,000 rows, six keystrokes, median ns: full {}, incremental {}",
            median(0),
            median(1)
        );
    }

    #[test]
    fn cache_reuses_keys_prunes_removed_rows_and_clears() {
        let generation = AtomicU64::new(1);
        let mut cache = RowSearchCache::default();
        let query = RowQuery::new("glass").unwrap();

        let first = "Intro\nPond\nGlass".to_owned();
        let other = "Outro\nLake\n".to_owned();
        let later = "Glass\nLake\n".to_owned();

        let before: [Arc<[String]>; 1] = [Arc::from([first.clone(), other.clone()])];
        assert_eq!(
            filter_sections(&mut cache, &query, &before, &generation, 1),
            Some(vec![vec![0]])
        );
        assert_eq!(cache.keys.len(), 2);

        // append a new batch and confirm both existing and new matches show up
        let after: [Arc<[String]>; 1] = [Arc::from([first.clone(), other.clone(), later.clone()])];
        assert_eq!(
            filter_sections(&mut cache, &query, &after, &generation, 1),
            Some(vec![vec![0, 2]])
        );
        assert_eq!(cache.keys.len(), 3);

        // duplicate row texts inside one section both match without extra entries
        let dupes: [Arc<[String]>; 1] = [Arc::from([first.clone(), first.clone()])];
        assert_eq!(
            filter_sections(&mut cache, &query, &dupes, &generation, 1),
            Some(vec![vec![0, 1]])
        );
        assert_eq!(cache.keys.len(), 1);

        // plant a sentinel value to prove cached keys are reused rather than recomputed
        cache
            .keys
            .insert(first.clone(), Arc::from("sentinel_cached_key"));
        let sentinel = RowQuery::new("sentinel_cached_key").unwrap();
        assert_eq!(
            filter_sections(&mut cache, &sentinel, &before, &generation, 1),
            Some(vec![vec![0]])
        );

        // removing a row prunes its stale key on the next finished search
        let pruned: [Arc<[String]>; 1] = [Arc::from([other.clone()])];
        let miss = RowQuery::new("zzz").unwrap();
        assert_eq!(
            filter_sections(&mut cache, &miss, &pruned, &generation, 1),
            Some(vec![vec![]])
        );
        assert!(!cache.keys.contains_key(&first));
        assert!(cache.keys.contains_key(&other));

        cache.clear();
        assert!(cache.keys.is_empty());
        assert_eq!(cache.keys.capacity(), 0);
    }

    #[test]
    fn equal_inputs_adopt_the_new_arc() {
        let mut cache = RowSearchCache::default();
        let old: [Arc<[String]>; 1] = [Arc::from(["Glass".to_owned()])];
        let new: [Arc<[String]>; 1] = [Arc::from(["Glass".to_owned()])];
        assert!(!cache.matches_inputs(&old));
        cache.rebuild(&old, &AtomicU64::new(1), 1).unwrap();
        assert!(cache.matches_inputs(&new));
        assert!(Arc::ptr_eq(&cache.sections[0].texts, &new[0]));
    }

    #[test]
    fn filter_sections_cancels_on_stale_generation_and_handles_large_batches() {
        let mut cache = RowSearchCache::default();
        cache.keys.insert(
            "Keep\nMe\n".to_owned(),
            Arc::from(RowQuery::key("Keep\nMe\n")),
        );

        // mismatched generation returns None immediately and preserves existing keys
        let stale_gen = AtomicU64::new(2);
        let query = RowQuery::new("target").unwrap();
        let small: [Arc<[String]>; 1] = [Arc::from(["Target\nArtist\n".to_owned()])];
        assert_eq!(
            filter_sections(&mut cache, &query, &small, &stale_gen, 1),
            None
        );
        assert!(cache.keys.contains_key("Keep\nMe\n"));

        // matching generation completes across multiple 64-row cancellation strides
        let live_gen = AtomicU64::new(5);
        let section_a: Vec<String> = (0..80)
            .map(|i| {
                if i == 0 || i == 70 {
                    format!("Target {i}\nArtist\n")
                } else {
                    format!("Track {i}\nArtist\n")
                }
            })
            .collect();
        let section_b: Vec<String> = (0..70)
            .map(|i| {
                if i == 65 {
                    "Bonus\nTarget Band\n".to_owned()
                } else {
                    format!("Card {i}\nSub\n")
                }
            })
            .collect();
        let large: [Arc<[String]>; 2] = [Arc::from(section_a), Arc::from(section_b)];
        assert_eq!(
            filter_sections(&mut cache, &query, &large, &live_gen, 5),
            Some(vec![vec![0, 70], vec![65]])
        );
        assert_eq!(cache.keys.len(), 150);
    }
}
