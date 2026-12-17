//! The songs played, which the History page shows signed out and Smart
//! Shuffle reads.

use std::{
    collections::{HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

use serde::{Deserialize, Serialize};

use super::{HISTORY_SAVES, Saves, data_dir, new_id, read_json};

/// The songs played, newest first, one entry per song. Kept in memory until
/// `save`, so a song's start never waits on the disk.
#[derive(Debug)]
pub struct History {
    // A background save borrows a stable snapshot; copy only if a play arrives mid-write.
    tracks: Arc<VecDeque<crate::api::Track>>,
    /// Songs whose latest play was too short to count.
    skipped: Arc<HashSet<String>>,
    /// Ties `history-recent.json` delta saves to the full `history.json` batch.
    batch: String,
    /// Plays recorded since the current batch started.
    recent: usize,
    /// Bumped with each play; counts as saved only once a background write finishes.
    revision: u64,
    saved: u64,
}

impl Default for History {
    fn default() -> Self {
        Self {
            tracks: Arc::default(),
            skipped: Arc::default(),
            batch: new_id(),
            recent: 0,
            revision: 0,
            saved: 0,
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub(super) struct SavedHistory {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    batch: Option<String>,
    #[serde(default)]
    pub(super) tracks: Vec<crate::api::Track>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    skipped: Option<HashSet<String>>,
}

enum TrackSlice<'a> {
    Whole(&'a VecDeque<crate::api::Track>),
    Prefix(&'a VecDeque<crate::api::Track>, usize),
}

impl Serialize for TrackSlice<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Whole(tracks) => tracks.serialize(serializer),
            Self::Prefix(tracks, count) => serializer.collect_seq(tracks.iter().take(*count)),
        }
    }
}

#[derive(Serialize)]
struct SavedHistoryRef<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    batch: Option<&'a str>,
    tracks: TrackSlice<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    skipped: Option<&'a HashSet<String>>,
}

const HISTORY_LIMIT: usize = 500;
/// Plays only prepend to the list; roll over to a fresh full file after this many deltas.
const BATCH_SIZE: usize = 24;

static WRITTEN_BATCH: Mutex<Option<String>> = Mutex::new(None);

fn history_path() -> PathBuf {
    data_dir().join("history.json")
}

fn recent_path(history: &Path) -> PathBuf {
    history.with_file_name("history-recent.json")
}

impl History {
    pub fn load() -> Self {
        Self::load_from(&history_path(), &WRITTEN_BATCH)
    }

    fn load_from(path: &Path, written_batch: &Mutex<Option<String>>) -> Self {
        let Some(saved) = read_json::<SavedHistory>(path) else {
            *written_batch.lock().unwrap_or_else(PoisonError::into_inner) = None;
            return Self::default();
        };
        if let Some(stamp) = saved.batch.filter(|b| !b.is_empty()) {
            *written_batch.lock().unwrap_or_else(PoisonError::into_inner) = Some(stamp.clone());
            if let Some(head) = read_json::<SavedHistory>(&recent_path(path))
                && head.batch.as_deref() == Some(stamp.as_str())
                && let Some(head_skipped) = head.skipped
            {
                return Self::from_merged(head.tracks, saved.tracks, head_skipped, stamp);
            }
            return Self::from_merged(
                Vec::new(),
                saved.tracks,
                saved.skipped.unwrap_or_default(),
                stamp,
            );
        }
        *written_batch.lock().unwrap_or_else(PoisonError::into_inner) = None;
        Self::from_merged(
            Vec::new(),
            saved.tracks,
            saved.skipped.unwrap_or_default(),
            new_id(),
        )
    }

    fn from_merged(
        head: Vec<crate::api::Track>,
        tail: Vec<crate::api::Track>,
        mut skipped: HashSet<String>,
        batch: String,
    ) -> Self {
        let cap = (head.len() + tail.len()).min(HISTORY_LIMIT);
        let mut tracks = VecDeque::with_capacity(cap);
        let mut seen = HashSet::with_capacity(cap);
        let mut recent = 0usize;
        for track in head {
            if tracks.len() >= HISTORY_LIMIT {
                break;
            }
            if seen.insert(track.id.clone()) {
                tracks.push_back(track);
                recent += 1;
            }
        }
        for track in tail {
            if tracks.len() >= HISTORY_LIMIT {
                break;
            }
            if seen.insert(track.id.clone()) {
                tracks.push_back(track);
            }
        }
        skipped.retain(|id| seen.contains(id));
        Self {
            tracks: Arc::new(tracks),
            skipped: Arc::new(skipped),
            batch,
            recent,
            revision: 0,
            saved: 0,
        }
    }

    /// Newest first.
    pub fn tracks(&self) -> impl Iterator<Item = &crate::api::Track> {
        self.tracks.iter()
    }

    /// Those heard long enough to count, newest first.
    pub fn heard(&self) -> impl Iterator<Item = &crate::api::Track> {
        self.tracks.iter().filter(|t| !self.skipped.contains(&t.id))
    }

    /// Puts `track` first, dropping an earlier play of it; it is left out of
    /// `heard` until `mark_heard`.
    pub fn record(&mut self, track: &crate::api::Track) {
        if self.recent >= BATCH_SIZE {
            self.restart_batch();
        }
        self.recent += 1;
        let tracks = Arc::make_mut(&mut self.tracks);
        tracks.retain(|t| t.id != track.id);
        if !self.skipped.contains(&track.id) {
            Arc::make_mut(&mut self.skipped).insert(track.id.clone());
        }
        // Its page's own ID, which here would send another play's removal.
        let track = crate::api::Track {
            set_video_id: None,
            ..track.clone()
        };
        tracks.push_front(track);
        self.trim();
        self.revision += 1;
    }

    /// Takes the song out for `put_back`, where it was; its skip stays, so
    /// one heard long enough meanwhile comes back heard.
    pub fn remove(&mut self, id: &str) -> Option<(crate::api::Track, usize)> {
        let at = self.tracks.iter().position(|t| t.id == id)?;
        let track = Arc::make_mut(&mut self.tracks).remove(at)?;
        self.restart_batch();
        self.revision += 1;
        Some((track, at))
    }

    /// Unless it has played again since.
    pub fn put_back(&mut self, track: crate::api::Track, at: usize) {
        if self.tracks.iter().all(|t| t.id != track.id) {
            let tracks = Arc::make_mut(&mut self.tracks);
            tracks.insert(at.min(tracks.len()), track);
            self.trim();
            self.restart_batch();
            self.revision += 1;
        }
    }

    fn restart_batch(&mut self) {
        self.batch = new_id();
        self.recent = 0;
    }

    fn trim(&mut self) {
        if self.tracks.len() > HISTORY_LIMIT
            && let Some(dropped) = Arc::make_mut(&mut self.tracks).pop_back()
        {
            self.remove_skip(&dropped.id);
        }
    }

    fn remove_skip(&mut self, id: &str) -> bool {
        if let Some(skipped) = Arc::get_mut(&mut self.skipped) {
            return skipped.remove(id);
        }
        self.skipped.contains(id) && Arc::make_mut(&mut self.skipped).remove(id)
    }

    pub fn mark_heard(&mut self, id: &str) {
        if self.remove_skip(id) {
            self.revision += 1;
        }
    }

    /// A copy to save and the revision it holds, if there are plays not
    /// yet known to be saved.
    pub fn unsaved(&self) -> Option<(Self, u64)> {
        (self.revision != self.saved).then(|| {
            let copy = Self {
                tracks: self.tracks.clone(),
                skipped: self.skipped.clone(),
                batch: self.batch.clone(),
                recent: self.recent,
                revision: 0,
                saved: 0,
            };
            (copy, self.revision)
        })
    }

    /// Records that a copy from `unsaved` was written.
    pub fn saved_up_to(&mut self, revision: u64) {
        self.saved = self.saved.max(revision);
    }

    /// Returns whether it was saved.
    pub fn save(&self, ticket: u64) -> bool {
        self.save_to(ticket, &history_path(), &HISTORY_SAVES, &WRITTEN_BATCH)
    }

    fn save_to(
        &self,
        ticket: u64,
        path: &Path,
        saves: &Saves,
        written_batch: &Mutex<Option<String>>,
    ) -> bool {
        saves.save_with(ticket, || {
            let recent = recent_path(path);
            let same_batch = written_batch
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_deref()
                == Some(self.batch.as_str());
            if !same_batch {
                let full = SavedHistoryRef {
                    batch: Some(self.batch.as_str()),
                    tracks: TrackSlice::Whole(&self.tracks),
                    skipped: (!self.skipped.is_empty()).then_some(&self.skipped),
                };
                if super::files::save_track_list(path, &full, self.tracks.len(), "the history") {
                    let _ = std::fs::remove_file(&recent);
                    *written_batch.lock().unwrap_or_else(PoisonError::into_inner) =
                        Some(self.batch.clone());
                    return true;
                }
                return false;
            }
            let count = self.recent.min(self.tracks.len());
            // Always write `skipped` in the delta so an empty set is distinct from a damaged file.
            let delta = SavedHistoryRef {
                batch: Some(self.batch.as_str()),
                tracks: TrackSlice::Prefix(&self.tracks, count),
                skipped: Some(&self.skipped),
            };
            if super::files::save_track_list(&recent, &delta, count, "recent history") {
                return true;
            }
            // Delta write failed: fall back to an unstamped full file so no stale delta hides it.
            let fallback = SavedHistoryRef {
                batch: None,
                tracks: TrackSlice::Whole(&self.tracks),
                skipped: (!self.skipped.is_empty()).then_some(&self.skipped),
            };
            if super::files::save_track_list(path, &fallback, self.tracks.len(), "the history") {
                let _ = std::fs::remove_file(&recent);
                *written_batch.lock().unwrap_or_else(PoisonError::into_inner) = None;
                return true;
            }
            false
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "offline history snapshot benchmark"]
    fn benchmark_history_snapshots() {
        use std::{
            hint::black_box,
            time::{Duration, Instant},
        };

        let mut history = History::default();
        for track in super::super::session::sample_playlist(HISTORY_LIMIT) {
            history.record(&track);
            history.mark_heard(&track.id);
        }
        let mut old = [Duration::ZERO; 31];
        let mut new = old;
        for (before, after) in old.iter_mut().zip(&mut new) {
            let start = Instant::now();
            let full = black_box(((*history.tracks).clone(), (*history.skipped).clone()));
            *before = start.elapsed();
            let start = Instant::now();
            for _ in 0..128 {
                black_box(history.unsaved().unwrap());
            }
            *after = start.elapsed() / 128;
            assert_eq!(full.0, *history.tracks);
        }
        old.sort_unstable();
        new.sort_unstable();
        eprintln!(
            "500-track history, median of 31 UI snapshots: {:?} -> {:?}",
            old[15], new[15],
        );
    }

    #[test]
    fn large_histories_round_trip_through_the_same_reader_as_small_ones() {
        let dir = std::env::temp_dir().join(format!("lily-history-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.json");
        let saves = Saves::new();
        let mut history = History::default();
        for (i, track) in super::super::session::sample_playlist(32)
            .iter()
            .enumerate()
        {
            history.record(track);
            if i == 0 || i == 31 {
                // No batch written yet, so each save is a full `history.json`.
                assert!(history.save_to(saves.ticket(), &path, &saves, &Mutex::new(None)));
                assert_eq!(
                    std::fs::read(&path).unwrap().starts_with(&[0x1f, 0x8b]),
                    i == 31
                );
                let loaded = History::load_from(&path, &Mutex::new(None));
                assert_eq!(loaded.tracks, history.tracks);
                assert_eq!(loaded.skipped, history.skipped);
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unchanged_skips_stay_shared_during_a_save() {
        let mut history = History::default();
        let mut tracks = super::super::session::sample_playlist(HISTORY_LIMIT + 1);
        let extra = tracks.pop().unwrap();
        for track in &tracks {
            history.record(track);
        }
        history.mark_heard(&tracks[0].id);
        let (pending, revision) = history.unsaved().unwrap();
        history.mark_heard(&tracks[0].id);
        assert_eq!(history.revision, revision);
        history.record(&tracks[1]);
        history.put_back(extra, 0);
        assert!(Arc::ptr_eq(&history.skipped, &pending.skipped));
        assert_eq!(history.tracks.len(), HISTORY_LIMIT);
    }

    #[test]
    fn history_stays_unsaved_until_its_latest_play_is_written() {
        let track = |id: &str| crate::api::Track {
            id: id.into(),
            ..Default::default()
        };
        let mut history = History::default();
        assert!(history.unsaved().is_none());
        history.record(&track("a"));
        let (pending, first) = history.unsaved().unwrap();
        assert!(Arc::ptr_eq(&history.tracks, &pending.tracks));
        assert!(Arc::ptr_eq(&history.skipped, &pending.skipped));
        // A play arriving while that copy is being written.
        history.record(&track("b"));
        history.mark_heard("a");
        assert_eq!(pending.tracks().count(), 1);
        assert_eq!(pending.heard().count(), 0);
        history.saved_up_to(first);
        let (copy, second) = history.unsaved().unwrap();
        assert_eq!(copy.tracks().count(), 2);
        history.saved_up_to(second);
        history.saved_up_to(first);
        assert!(history.unsaved().is_none());
    }

    #[test]
    fn only_songs_heard_long_enough_reach_listen_again() {
        let track = |id: &str| crate::api::Track {
            id: id.into(),
            ..Default::default()
        };
        let mut history = History::default();
        history.record(&track("a"));
        history.record(&track("b"));
        history.mark_heard("a");
        let heard = |h: &History| h.heard().map(|t| t.id.clone()).collect::<Vec<_>>();
        assert_eq!(heard(&history), ["a"]);
        assert_eq!(history.tracks().count(), 2, "both are in the history");
        history.record(&track("a"));
        assert!(heard(&history).is_empty(), "a skipped replay");
    }

    #[test]
    fn a_removed_song_goes_back_where_it_was() {
        let track = |id: &str| crate::api::Track {
            id: id.into(),
            ..Default::default()
        };
        let ids = |h: &History| h.tracks().map(|t| t.id.clone()).collect::<Vec<_>>();
        let mut history = History::default();
        for id in ["c", "b", "a"] {
            history.record(&track(id));
        }
        history.saved_up_to(history.revision);
        let (removed, at) = history.remove("b").unwrap();
        assert!(history.unsaved().is_some(), "saved without it");
        assert_eq!((ids(&history), at), (vec!["a".into(), "c".into()], 1));
        assert!(history.remove("b").is_none());
        history.mark_heard("b");
        history.put_back(removed, at);
        assert_eq!(ids(&history), ["a", "b", "c"]);
        assert!(history.heard().any(|t| t.id == "b"), "heard meanwhile");

        let (again, at) = history.remove("a").unwrap();
        history.record(&track("a"));
        history.put_back(again, at);
        assert_eq!(ids(&history), ["a", "b", "c"], "played again meanwhile");
    }

    #[test]
    fn a_play_keeps_no_row_id_of_its_page() {
        let mut history = History::default();
        history.record(&crate::api::Track {
            id: "a".into(),
            set_video_id: Some("token".into()),
            ..Default::default()
        });
        assert_eq!(history.tracks().next().unwrap().set_video_id, None);
    }

    #[test]
    fn delta_window_rolls_over_at_25th_play_and_mark_heard_stays_small() {
        let dir = std::env::temp_dir().join(format!("lily-history-delta-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.json");
        let recent = recent_path(&path);
        let saves = Saves::new();
        let written = Mutex::new(None);

        let track = |id: &str| crate::api::Track {
            id: id.into(),
            title: format!("Track {id}"),
            ..Default::default()
        };

        // Initial full save establishes the batch on disk.
        let mut history = History::default();
        for n in 0..HISTORY_LIMIT {
            history.record(&track(&format!("seed-{n:03}")));
            history.mark_heard(&format!("seed-{n:03}"));
        }
        history.restart_batch();
        assert!(history.save_to(saves.ticket(), &path, &saves, &written));
        assert!(!recent.exists());
        let initial_bytes = std::fs::read(&path).unwrap();

        // 24 plays stay in history-recent.json without rewriting history.json.
        for i in 1..=BATCH_SIZE {
            let id = format!("play-{i:02}");
            history.record(&track(&id));
            assert!(history.save_to(saves.ticket(), &path, &saves, &written));
            assert_eq!(std::fs::read(&path).unwrap(), initial_bytes);
            assert!(recent.exists());
            if i % 2 == 0 {
                history.mark_heard(&id);
                assert!(history.save_to(saves.ticket(), &path, &saves, &written));
                assert_eq!(std::fs::read(&path).unwrap(), initial_bytes);
            }
            let reloaded = History::load_from(&path, &Mutex::new(None));
            assert_eq!(reloaded.tracks, history.tracks);
            assert_eq!(reloaded.skipped, history.skipped);
        }

        // 25th play rolls over the batch, rewrites history.json, and removes history-recent.json.
        history.record(&track("play-25"));
        assert!(history.save_to(saves.ticket(), &path, &saves, &written));
        assert_ne!(std::fs::read(&path).unwrap(), initial_bytes);
        assert!(!recent.exists());
        assert_eq!(history.tracks.len(), HISTORY_LIMIT);

        // mark_heard writes a tiny delta even when it clears the final skipped track.
        let after_rollover = std::fs::read(&path).unwrap();
        for id in (1..=BATCH_SIZE).filter(|i| i % 2 == 1) {
            history.mark_heard(&format!("play-{id:02}"));
        }
        history.mark_heard("play-25");
        assert!(history.skipped.is_empty());
        assert!(history.save_to(saves.ticket(), &path, &saves, &written));
        assert_eq!(std::fs::read(&path).unwrap(), after_rollover);
        assert!(recent.exists());
        let reloaded = History::load_from(&path, &Mutex::new(None));
        assert_eq!(reloaded.tracks, history.tracks);
        assert!(reloaded.skipped.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_and_put_back_rewrite_full_and_ignore_mismatched_or_damaged_deltas() {
        let dir = std::env::temp_dir().join(format!("lily-history-remove-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.json");
        let recent = recent_path(&path);
        let saves = Saves::new();
        let written = Mutex::new(None);
        let track = |id: &str| crate::api::Track {
            id: id.into(),
            title: format!("Title {id}"),
            ..Default::default()
        };

        let mut history = History::default();
        history.record(&track("a"));
        assert!(history.save_to(saves.ticket(), &path, &saves, &written));
        history.record(&track("b"));
        assert!(history.save_to(saves.ticket(), &path, &saves, &written));
        let stale_recent = std::fs::read(&recent).unwrap();

        // Removing a song restarts the batch, rewrites history.json, and deletes the old delta.
        let (removed, at) = history.remove("b").unwrap();
        assert!(history.save_to(saves.ticket(), &path, &saves, &written));
        assert!(!recent.exists());

        // A stale delta from an older batch must not resurrect the removed track.
        std::fs::write(&recent, &stale_recent).unwrap();
        let reloaded = History::load_from(&path, &Mutex::new(None));
        assert_eq!(
            reloaded.tracks().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["a"]
        );

        // put_back also rewrites full history.json and removes any stale delta.
        history.mark_heard("b");
        history.put_back(removed, at);
        assert!(history.save_to(saves.ticket(), &path, &saves, &written));
        assert!(!recent.exists());
        let reloaded = History::load_from(&path, &Mutex::new(None));
        assert_eq!(
            reloaded.tracks().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["b", "a"]
        );
        assert_eq!(
            reloaded.heard().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["b"]
        );

        // Damaged delta lacking `skipped` is ignored so skipped tracks stay skipped.
        let damaged = format!(r#"{{"batch":"{}","tracks":[]}}"#, history.batch);
        std::fs::write(&recent, damaged).unwrap();
        let reloaded = History::load_from(&path, &Mutex::new(None));
        assert_eq!(
            reloaded.heard().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["b"]
        );

        // Failed delta write falls back to an unstamped full history.json.
        std::fs::remove_file(&recent).unwrap();
        std::fs::create_dir(&recent).unwrap();
        history.record(&track("c"));
        assert!(history.save_to(saves.ticket(), &path, &saves, &written));
        assert!(written.lock().unwrap().is_none());
        std::fs::remove_dir(&recent).unwrap();
        let reloaded = History::load_from(&path, &Mutex::new(None));
        assert_eq!(
            reloaded.tracks().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["c", "b", "a"]
        );

        // Legacy history.json without a `batch` field loads cleanly and deduplicates.
        std::fs::write(
            &path,
            br#"{"tracks":[{"id":"x"},{"id":"y"},{"id":"x"}],"skipped":["y","ghost"]}"#,
        )
        .unwrap();
        let legacy_written = Mutex::new(Some("old-batch".to_owned()));
        let legacy = History::load_from(&path, &legacy_written);
        assert!(legacy_written.lock().unwrap().is_none());
        assert_eq!(
            legacy.tracks().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["x", "y"]
        );
        assert_eq!(
            legacy.heard().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["x"]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
