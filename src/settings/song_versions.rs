//! Persistent 512-entry LRU cache mapping music video IDs to their official song versions.

use std::path::{Path, PathBuf};

use super::{SONG_VERSIONS_SAVES, data_dir, read_json_within, save_json};
use crate::{api::Track, lru::LruCache};

const MAX_ENTRIES: usize = 512;
const MAX_BYTES: u64 = 1 << 20;

const FILE: &str = "song-versions-2.json";

fn path() -> PathBuf {
    data_dir().join(FILE)
}

/// Ordered LRU cache of resolved video-to-song swaps; transient errors are never stored.
pub struct SongVersionsCache {
    cache: LruCache<String, Option<Track>>,
}

impl Default for SongVersionsCache {
    fn default() -> Self {
        Self::new(MAX_ENTRIES)
    }
}

impl SongVersionsCache {
    fn new(limit: usize) -> Self {
        Self {
            cache: LruCache::new(limit),
        }
    }

    pub fn load() -> Self {
        Self::load_in(&data_dir())
    }

    fn load_in(dir: &Path) -> Self {
        let (file, old) = (dir.join(FILE), dir.join("song-versions.json"));
        if file.is_file() {
            // Left over should removing it have failed once carried.
            let _ = std::fs::remove_file(old);
            return Self::load_from(&file, MAX_ENTRIES);
        }
        // Its "no song version" answers came from a stricter match, so only songs carry over.
        let mut loaded = Self::load_from(&old, MAX_ENTRIES);
        if old.exists() {
            loaded.cache.retain(|_, song| song.is_some());
            // Written before the old file goes, so a session with no lookup keeps them.
            if save_json(&file, &loaded.snapshot(), "song versions") {
                let _ = std::fs::remove_file(old);
            }
        }
        loaded
    }

    fn load_from(file: &Path, limit: usize) -> Self {
        let mut cache = LruCache::new(limit);
        if let Some(entries) = read_json_within::<Vec<(String, Option<Track>)>>(file, MAX_BYTES) {
            for (id, song) in entries {
                if !id.is_empty() {
                    cache.set(id, song);
                }
            }
        }
        Self { cache }
    }

    /// Looks up `video_id`, promoting a hit to MRU.
    pub fn get(&mut self, video_id: &str) -> Option<Option<&Track>> {
        self.cache.get(video_id).map(Option::as_ref)
    }

    /// Reads `video_id` without changing recency order.
    pub fn peek(&self, video_id: &str) -> Option<Option<&Track>> {
        self.cache.peek(video_id).map(Option::as_ref)
    }

    /// Stores a confirmed result (`Some(song)` or `None` for no song version), evicting LRU past 512.
    pub fn put(&mut self, video_id: String, song: Option<Track>) {
        self.cache.set(video_id, song);
    }

    /// Snapshot ordered oldest-to-newest so LRU recency survives restarts.
    pub fn snapshot(&self) -> Vec<(String, Option<Track>)> {
        self.cache
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// Writes `entries` atomically under `SONG_VERSIONS_SAVES`.
    pub fn save_entries(ticket: u64, entries: &[(String, Option<Track>)]) -> bool {
        SONG_VERSIONS_SAVES.save(ticket, &path(), &entries, "song versions")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: &str) -> Track {
        Track {
            id: id.into(),
            title: format!("Song {id}"),
            ..Track::default()
        }
    }

    #[test]
    fn evicts_oldest_used_and_round_trips_recency_on_disk() {
        let dir = std::env::temp_dir().join(format!("lily-song-versions-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("song-versions.json");

        let mut cache = SongVersionsCache::new(3);
        cache.put("v1".into(), Some(track("s1")));
        cache.put("v2".into(), None);
        cache.put("v3".into(), Some(track("s3")));
        // Touch v1 so v2 becomes the least-recently used entry.
        assert_eq!(cache.get("v1").unwrap().unwrap().id, "s1");
        cache.put("v4".into(), Some(track("s4")));
        assert!(cache.peek("v2").is_none());
        assert!(cache.peek("v1").is_some());

        let snap = cache.snapshot();
        crate::settings::save_json(&file, &snap, "test song versions");
        let mut reloaded = SongVersionsCache::load_from(&file, 3);
        assert_eq!(reloaded.get("v1").unwrap().unwrap().id, "s1");
        assert_eq!(reloaded.get("v4").unwrap().unwrap().id, "s4");
        assert!(reloaded.peek("v2").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_old_files_no_song_answers_go_once() {
        let dir = std::env::temp_dir().join(format!("lily-song-versions-2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let old = dir.join("song-versions.json");
        let entries = [
            ("v1".to_owned(), Some(track("s1"))),
            ("v2".to_owned(), None),
        ];
        crate::settings::save_json(&old, &entries, "test song versions");

        // A folder in the new file's place fails the save, so the old file stays.
        std::fs::create_dir(dir.join(FILE)).unwrap();
        let unsaved = SongVersionsCache::load_in(&dir);
        assert!(unsaved.peek("v1").is_some());
        assert!(old.exists(), "kept until carried");
        std::fs::remove_dir(dir.join(FILE)).unwrap();

        let loaded = SongVersionsCache::load_in(&dir);
        assert_eq!(loaded.peek("v1").unwrap().unwrap().id, "s1");
        assert!(
            loaded.peek("v2").is_none(),
            "asked again with today's match"
        );
        assert!(!old.exists());
        crate::settings::save_json(&old, &entries, "test song versions");
        let carried = SongVersionsCache::load_in(&dir);
        assert!(carried.peek("v1").is_some(), "saved as it went");
        assert!(!old.exists(), "a left-over old file goes too");

        crate::settings::save_json(&dir.join(FILE), &entries, "test song versions");
        let reloaded = SongVersionsCache::load_in(&dir);
        assert_eq!(reloaded.peek("v2"), Some(None), "new answers stay");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
