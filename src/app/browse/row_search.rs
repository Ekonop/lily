//! Narrowing rows by a search across case, accents, width, Chinese form and script.

use std::{
    cell::Cell,
    collections::HashMap,
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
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

/// Contiguous folded keys for the last completed `inputs` snapshot so consecutive
/// keystrokes on the same page scan flat slices with zero HashMap lookups or rebuilds.
#[derive(Default)]
struct FlatSearchCache {
    valid: bool,
    section_lens: Vec<usize>,
    raw: Vec<String>,
    keys: Vec<String>,
}

impl FlatSearchCache {
    fn matches_inputs<S: AsRef<[String]>>(&self, inputs: &[S]) -> bool {
        if !self.valid || self.section_lens.len() != inputs.len() {
            return false;
        }
        let mut offset = 0;
        for (section, &len) in inputs.iter().zip(&self.section_lens) {
            let slice = section.as_ref();
            if slice.len() != len || self.raw[offset..offset + len] != *slice {
                return false;
            }
            offset += len;
        }
        true
    }
}

/// Folded keys by row text, so a new batch only folds its new rows.
#[derive(Default)]
pub struct RowSearchCache {
    keys: HashMap<String, String>,
    flat: FlatSearchCache,
}

impl RowSearchCache {
    pub fn clear(&mut self) {
        self.keys = HashMap::new();
        self.flat = FlatSearchCache::default();
    }
}

/// Each section's matching rows, or `None` once `generation` moves on.
pub fn filter_sections<S: AsRef<[String]>>(
    cache: &mut RowSearchCache,
    query: &RowQuery,
    inputs: &[S],
    generation: &AtomicU64,
    expected_gen: u64,
) -> Option<Vec<Vec<usize>>> {
    if generation.load(Ordering::Acquire) != expected_gen {
        return None;
    }

    // Fast path: when inputs match the cached snapshot, scan flat folded keys
    // without allocating, hashing, or rebuilding `cache.keys`.
    if cache.flat.matches_inputs(inputs) {
        let mut out = Vec::with_capacity(cache.flat.section_lens.len());
        let mut offset = 0usize;
        let mut checked = 0usize;
        for &len in &cache.flat.section_lens {
            let mut matched = Vec::new();
            for (index, key) in cache.flat.keys[offset..offset + len].iter().enumerate() {
                if checked > 0
                    && checked.is_multiple_of(CANCEL_STRIDE)
                    && generation.load(Ordering::Acquire) != expected_gen
                {
                    return None;
                }
                checked += 1;
                if query.matches(key) {
                    matched.push(index);
                }
            }
            offset += len;
            out.push(matched);
        }
        if generation.load(Ordering::Acquire) != expected_gen {
            return None;
        }
        return Some(out);
    }

    let total_rows: usize = inputs.iter().map(|s| s.as_ref().len()).sum();
    let mut kept = HashMap::with_capacity(total_rows);
    let mut flat_raw = Vec::with_capacity(total_rows);
    let mut flat_keys = Vec::with_capacity(total_rows);
    let mut section_lens = Vec::with_capacity(inputs.len());
    let mut out = Vec::with_capacity(inputs.len());
    let mut checked = 0usize;
    for section in inputs {
        let slice = section.as_ref();
        section_lens.push(slice.len());
        let mut matched = Vec::new();
        for (index, text) in slice.iter().enumerate() {
            if checked > 0
                && checked.is_multiple_of(CANCEL_STRIDE)
                && generation.load(Ordering::Acquire) != expected_gen
            {
                cache.keys.extend(kept);
                cache.flat.valid = false;
                return None;
            }
            checked += 1;
            let hit = if let Some(key) = kept.get(text.as_str()) {
                flat_raw.push(text.clone());
                flat_keys.push(key.clone());
                query.matches(key)
            } else if let Some((owned, key)) = cache.keys.remove_entry(text.as_str()) {
                let hit = query.matches(&key);
                flat_raw.push(text.clone());
                flat_keys.push(key.clone());
                kept.insert(owned, key);
                hit
            } else {
                let key = RowQuery::key(text);
                let hit = query.matches(&key);
                flat_raw.push(text.clone());
                flat_keys.push(key.clone());
                kept.insert(text.to_owned(), key);
                hit
            };
            if hit {
                matched.push(index);
            }
        }
        out.push(matched);
    }
    if generation.load(Ordering::Acquire) != expected_gen {
        cache.keys.extend(kept);
        cache.flat.valid = false;
        return None;
    }
    cache.keys = kept;
    cache.flat = FlatSearchCache {
        valid: true,
        section_lens,
        raw: flat_raw,
        keys: flat_keys,
    };
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finds(query: &str, text: &str) -> bool {
        let query = RowQuery::new(query).expect("non-blank query");
        query.matches(&RowQuery::key(text))
    }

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
    fn cache_reuses_keys_prunes_removed_rows_and_clears() {
        let generation = AtomicU64::new(1);
        let mut cache = RowSearchCache::default();
        let query = RowQuery::new("glass").unwrap();

        let first = "Intro\nPond\nGlass".to_owned();
        let other = "Outro\nLake\n".to_owned();
        let later = "Glass\nLake\n".to_owned();

        let before = vec![vec![first.clone(), other.clone()]];
        assert_eq!(
            filter_sections(&mut cache, &query, &before, &generation, 1),
            Some(vec![vec![0]])
        );
        assert_eq!(cache.keys.len(), 2);

        // append a new batch and confirm both existing and new matches show up
        let after = vec![vec![first.clone(), other.clone(), later.clone()]];
        assert_eq!(
            filter_sections(&mut cache, &query, &after, &generation, 1),
            Some(vec![vec![0, 2]])
        );
        assert_eq!(cache.keys.len(), 3);

        // duplicate row texts inside one section both match without extra entries
        let dupes = vec![vec![first.clone(), first.clone()]];
        assert_eq!(
            filter_sections(&mut cache, &query, &dupes, &generation, 1),
            Some(vec![vec![0, 1]])
        );
        assert_eq!(cache.keys.len(), 1);

        // plant a sentinel value to prove cached keys are reused rather than recomputed
        cache
            .keys
            .insert(first.clone(), "sentinel_cached_key".to_owned());
        let sentinel = RowQuery::new("sentinel_cached_key").unwrap();
        assert_eq!(
            filter_sections(&mut cache, &sentinel, &before, &generation, 1),
            Some(vec![vec![0]])
        );

        // removing a row prunes its stale key on the next finished search
        let pruned = vec![vec![other.clone()]];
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
    fn filter_sections_cancels_on_stale_generation_and_handles_large_batches() {
        let mut cache = RowSearchCache::default();
        cache
            .keys
            .insert("Keep\nMe\n".to_owned(), RowQuery::key("Keep\nMe\n"));

        // mismatched generation returns None immediately and preserves existing keys
        let stale_gen = AtomicU64::new(2);
        let query = RowQuery::new("target").unwrap();
        let small = vec![vec!["Target\nArtist\n".to_owned()]];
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
        let large = vec![section_a, section_b];
        assert_eq!(
            filter_sections(&mut cache, &query, &large, &live_gen, 5),
            Some(vec![vec![0, 70], vec![65]])
        );
        assert_eq!(cache.keys.len(), 150);
    }
}
