//! The songs played, which the History page shows signed out and Smart
//! Shuffle reads.

use std::{
    collections::{HashSet, VecDeque},
    path::PathBuf,
    sync::Arc,
};

use serde::{Deserialize, Serialize};

use super::{HISTORY_SAVES, data_dir, read_json};

/// The songs played, newest first, one entry per song. Kept in memory until
/// `save`, so a song's start never waits on the disk.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct History {
    // A background save borrows a stable snapshot. Copy the collection only
    // if another play actually arrives before that write has finished.
    tracks: Arc<VecDeque<crate::api::Track>>,
    /// Songs whose latest play was too short to count.
    #[serde(default, skip_serializing_if = "HashSet::is_empty")]
    skipped: Arc<HashSet<String>>,
    /// Bumped with each play, and how far a save is known to have got: a
    /// copy handed to a background save counts only once it is written, so
    /// the save on exit still writes plays that one never did.
    #[serde(skip)]
    revision: u64,
    #[serde(skip)]
    saved: u64,
}

const HISTORY_LIMIT: usize = 500;

fn history_path() -> PathBuf {
    data_dir().join("history.json")
}

impl History {
    pub fn load() -> Self {
        read_json(&history_path()).unwrap_or_default()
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
        self.revision += 1;
        Some((track, at))
    }

    /// Unless it has played again since.
    pub fn put_back(&mut self, track: crate::api::Track, at: usize) {
        if self.tracks.iter().all(|t| t.id != track.id) {
            let tracks = Arc::make_mut(&mut self.tracks);
            tracks.insert(at.min(tracks.len()), track);
            self.trim();
            self.revision += 1;
        }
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
        HISTORY_SAVES.save_with(ticket, || {
            super::files::save_track_list(&history_path(), self, self.tracks.len(), "the history")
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
        let path =
            std::env::temp_dir().join(format!("lily-history-{}.json", super::super::new_id()));
        let mut history = History::default();
        for (i, track) in super::super::session::sample_playlist(32)
            .iter()
            .enumerate()
        {
            history.record(track);
            if i == 0 || i == 31 {
                assert!(super::super::files::save_track_list(
                    &path,
                    &history,
                    i + 1,
                    "test history"
                ));
                assert_eq!(
                    std::fs::read(&path).unwrap().starts_with(&[0x1f, 0x8b]),
                    i == 31
                );
                let loaded: History = read_json(&path).unwrap();
                assert_eq!(loaded.tracks, history.tracks);
                assert_eq!(loaded.skipped, history.skipped);
            }
        }
        std::fs::remove_file(path).unwrap();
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
        let json = serde_json::to_vec(&pending).unwrap();
        let restored: History = serde_json::from_slice(&json).unwrap();
        assert_eq!(restored.tracks().next().unwrap().id, "a");
        assert_eq!(restored.heard().count(), 0);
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
}
