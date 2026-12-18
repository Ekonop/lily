//! Disk-backed LRU cache of Automix v9 analyses, keyed by `"{id}-{itag}"` and file size.

#[cfg(test)]
use std::sync::{Mutex, PoisonError};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::{AUTOMIX_SAVES, data_dir, read_json_within, try_write_json_gz};
use crate::audio::AutomixAnalyses;

/// Hard ceiling against corrupt files; 2,000 entries fit well inside a few megabytes.
const MAX_FILE_BYTES: u64 = 16 << 20;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Entry {
    /// File byte size, since YouTube may re-encode a stream under the same key.
    bytes: u64,
    /// Unix timestamp in seconds of the most recent read or write.
    used: u64,
    analyses: Arc<AutomixAnalyses>,
}

/// LRU cache of per-file Automix analyses, persisted atomically to `%APPDATA%\Lily\automix.json`.
#[derive(Debug, Default, Clone)]
pub struct AutomixMemory {
    files: HashMap<String, Entry>,
    revision: u64,
    saved: u64,
}

impl Serialize for AutomixMemory {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.files.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for AutomixMemory {
    /// Decodes each entry individually so one damaged record drops only itself.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut files = HashMap::new();
        super::read_map_each::<Entry, _>(deserializer, |key, entry| {
            if entry.bytes > 0 {
                files.insert(key, entry);
            }
        })?;
        if files.len() > Self::LIMIT {
            let mut order: Vec<(u64, String)> =
                files.iter().map(|(k, e)| (e.used, k.clone())).collect();
            order.sort_unstable_by_key(|(used, _)| *used);
            for (_, key) in order.into_iter().take(files.len() - Self::LIMIT) {
                files.remove(&key);
            }
        }
        Ok(Self {
            files,
            revision: 0,
            saved: 0,
        })
    }
}

fn automix_path() -> PathBuf {
    data_dir().join("automix.json")
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl AutomixMemory {
    pub const LIMIT: usize = 2_000;

    /// Builds the canonical cache key for a YouTube video ID and format itag.
    pub fn key(id: &str, itag: u32) -> String {
        format!("{id}-{itag}")
    }

    pub fn load() -> Self {
        read_json_within(&automix_path(), MAX_FILE_BYTES).unwrap_or_default()
    }

    #[cfg(test)]
    fn load_from(path: &std::path::Path) -> Option<Self> {
        read_json_within(path, MAX_FILE_BYTES)
    }

    /// Looks up cached analyses for `(key, bytes)`, bumping its LRU timestamp on hit.
    pub fn analyses(&mut self, key: &str, bytes: u64) -> Option<AutomixAnalyses> {
        self.analyses_at(key, bytes, unix_now())
    }

    pub fn analyses_at(&mut self, key: &str, bytes: u64, now: u64) -> Option<AutomixAnalyses> {
        let entry = self.files.get_mut(key)?;
        if entry.bytes != bytes {
            return None;
        }
        // A day's move is worth a save, so LRU order survives a restart.
        if now.saturating_sub(entry.used) >= 86_400 {
            self.revision += 1;
        }
        entry.used = now;
        Some((*entry.analyses).clone())
    }

    /// Bumps on every change worth saving, for callers to tell whether a call made one.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Stores `analyses` for `(key, bytes)`, merging same-size entries and evicting past `LIMIT`.
    pub fn keep(&mut self, analyses: AutomixAnalyses, key: &str, bytes: u64) -> bool {
        self.keep_at(analyses, key, bytes, unix_now())
    }

    pub fn keep_at(&mut self, analyses: AutomixAnalyses, key: &str, bytes: u64, now: u64) -> bool {
        if bytes == 0 {
            return false;
        }
        let kept = match self.files.get_mut(key) {
            Some(existing) if existing.bytes == bytes => {
                let merged = analyses.merged(&existing.analyses);
                if merged == *existing.analyses {
                    existing.used = now;
                    return false;
                }
                merged
            }
            _ => analyses,
        };
        self.files.insert(
            key.to_owned(),
            Entry {
                bytes,
                used: now,
                analyses: Arc::new(kept),
            },
        );
        self.trim();
        self.revision += 1;
        true
    }

    fn trim(&mut self) {
        while self.files.len() > Self::LIMIT {
            let Some(oldest) = self
                .files
                .iter()
                .min_by_key(|(_, e)| e.used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.files.remove(&oldest);
        }
    }

    /// Snapshot and revision if modified since the last confirmed save.
    pub fn unsaved(&self) -> Option<(Self, u64)> {
        (self.revision != self.saved).then(|| {
            let copy = Self {
                files: self.files.clone(),
                revision: 0,
                saved: 0,
            };
            (copy, self.revision)
        })
    }

    pub fn saved_up_to(&mut self, revision: u64) {
        self.saved = self.saved.max(revision);
    }

    pub fn save(&self, ticket: u64) -> bool {
        AUTOMIX_SAVES.save_with(ticket, || {
            let written = try_write_json_gz(&automix_path(), self);
            if let Err(e) = &written {
                log::warn!("could not save the Automix cache: {e}");
            }
            written.is_ok()
        })
    }
}

#[cfg(test)]
impl crate::audio::AutomixStore for Mutex<AutomixMemory> {
    fn get(&self, key: &str, bytes: u64) -> Option<AutomixAnalyses> {
        self.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .analyses(key, bytes)
    }

    fn put(&self, key: &str, bytes: u64, analyses: AutomixAnalyses) {
        self.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keep(analyses, key, bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hit_a_day_on_needs_saving_and_a_quick_one_does_not() {
        let mut memory = AutomixMemory::default();
        memory.keep_at(AutomixAnalyses::default(), "song", 100, 1_000);
        memory.saved_up_to(memory.revision());
        assert!(memory.analyses_at("song", 100, 1_000 + 86_399).is_some());
        assert!(memory.unsaved().is_none());
        assert!(
            memory
                .analyses_at("song", 100, 1_000 + 86_399 + 86_400)
                .is_some()
        );
        assert!(memory.unsaved().is_some());
    }

    #[test]
    fn keeps_analyses_per_file_and_drops_the_least_recently_used() {
        let start = 1_700_000_000u64;
        let mut memory = AutomixMemory::default();
        assert!(!memory.keep_at(AutomixAnalyses::default(), "song-0", 0, start));
        for i in 0..AutomixMemory::LIMIT {
            assert!(memory.keep_at(
                AutomixAnalyses::default(),
                &format!("song-{i}"),
                100,
                start + i as u64,
            ));
        }
        assert!(memory.analyses_at("song-0", 99, start + 5_000).is_none());
        assert!(memory.analyses_at("song-0", 100, start + 10_000).is_some());
        assert!(memory.keep_at(AutomixAnalyses::default(), "new", 100, start + 10_001));
        assert!(memory.analyses_at("song-1", 100, start + 10_002).is_none());
        assert!(memory.analyses_at("song-0", 100, start + 10_002).is_some());

        let json = serde_json::to_string(&memory).unwrap();
        let mut read: AutomixMemory = serde_json::from_str(&json).unwrap();
        assert!(read.analyses_at("new", 100, start + 10_003).is_some());
        assert_eq!(AutomixMemory::key("abc123", 251), "abc123-251");
    }

    #[test]
    fn resilient_decode_drops_only_corrupt_entries_and_saves_atomically() {
        let good = serde_json::to_string(&AutomixAnalyses::default()).unwrap();
        let json = format!(
            r#"{{
                "good-251": {{"bytes": 4200, "used": 100, "analyses": {good}}},
                "zero-251": {{"bytes": 0, "used": 100, "analyses": {good}}},
                "bad-beats": {{"bytes": 4200, "used": 100, "analyses": {{"version": 9, "intro": {{"frames": 10, "beats": {{"period": 0, "first": 0}}, "bass": false, "outro": 0, "build": 0, "ends_loud": false}}}}}},
                "garbage": "not an object"
            }}"#
        );
        let mut mem: AutomixMemory = serde_json::from_str(&json).unwrap();
        assert!(mem.analyses_at("good-251", 4200, 200).is_some());
        assert!(mem.analyses_at("zero-251", 0, 200).is_none());
        assert!(mem.analyses_at("bad-beats", 4200, 200).is_none());
        assert!(mem.analyses_at("garbage", 4200, 200).is_none());

        let path = std::env::temp_dir().join(format!("lily-automix-{}.json", std::process::id()));
        assert!(AUTOMIX_SAVES.save_with(AUTOMIX_SAVES.ticket(), || {
            try_write_json_gz(&path, &mem).is_ok()
        }));
        let mut loaded = AutomixMemory::load_from(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(loaded.analyses_at("good-251", 4200, 300).is_some());
    }

    #[test]
    fn merges_partial_windows_instead_of_overwriting() {
        let start = 1_700_000_000u64;
        let mut memory = AutomixMemory::default();
        let tail_only: AutomixAnalyses = serde_json::from_str(
            r#"{"version":10,"tail":{"end":96000,"analysis":{"frames":0,"bass":false,"voice":"unsung","outro":0,"build":0,"ends_loud":false}},"modelled":["tail"]}"#,
        )
        .unwrap();
        let intro_only: AutomixAnalyses = serde_json::from_str(
            r#"{"version":10,"intro":{"frames":0,"bass":false,"voice":{"sung":{"first":1000,"last":2000}},"outro":0,"build":0,"ends_loud":false},"modelled":[]}"#,
        )
        .unwrap();

        assert!(memory.keep_at(tail_only.clone(), "song-1", 100, start));
        assert!(memory.keep_at(intro_only.clone(), "song-1", 100, start + 1));

        let merged = memory.analyses_at("song-1", 100, start + 2).unwrap();
        assert_eq!(
            merged.tail, tail_only.tail,
            "tail kept when intro saves later"
        );
        assert_eq!(merged.intro, intro_only.intro, "intro added alongside tail");
        let modelled = merged.fresh(true).unwrap();
        assert_eq!(modelled.tail, tail_only.tail, "tail modelled flag kept");
        assert!(modelled.intro.is_none(), "intro unmodelled flag kept");

        // Re-merging identical windows refreshes LRU recency without dirtying the cache.
        let rev_before = memory.revision();
        assert!(!memory.keep_at(intro_only.clone(), "song-1", 100, start + 3));
        assert_eq!(memory.revision(), rev_before);

        // A different byte length means a re-encode and replaces rather than merges.
        assert!(memory.keep_at(intro_only.clone(), "song-1", 200, start + 4));
        let replaced = memory.analyses_at("song-1", 200, start + 5).unwrap();
        assert!(replaced.tail.is_none() && replaced.intro == intro_only.intro);
    }
}
