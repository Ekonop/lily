//! The queue and position kept from one run to the next.

use std::{
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use serde::{Deserialize, Serialize};

use super::{SESSION_SAVES, Saves, data_dir, new_id, read_json, read_json_within, save_json};
use crate::{api::Track, queue::Queue};

/// The queue and position at exit, restored paused on the next start.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Session {
    pub queue: Vec<Track>,
    pub index: usize,
    pub position: f64,
    /// Length of the current track, which feed cards do not carry.
    #[serde(default)]
    pub duration: f64,
    /// Queue entries Smart Shuffle put in.
    #[serde(default)]
    pub recommended: Vec<usize>,
    /// Queue entries the user queued.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queued: Vec<usize>,
    /// A fresh ID for every full write. An older bookmark left by a crash,
    /// another queue or a rollback can never reposition this one.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    snapshot: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct Bookmark {
    snapshot: String,
    index: usize,
    position: f64,
    duration: f64,
}

struct LastSession {
    revision: u64,
    queue_len: usize,
    window: Range<usize>,
    place: Bookmark,
}

impl LastSession {
    // True while `index` stays inside the already-written queue window with hysteresis.
    fn covers(&self, index: usize, queue_len: usize) -> bool {
        if self.queue_len != queue_len || !self.window.contains(&index) {
            return false;
        }
        if queue_len <= SESSION_QUEUE_LIMIT {
            return self.window == (0..queue_len);
        }
        let margin = SESSION_QUEUE_LIMIT / 4;
        let left_ok = self.window.start == 0 || index - self.window.start >= margin;
        let right_ok = self.window.end == queue_len || self.window.end - 1 - index >= margin;
        left_ok && right_ok
    }
}

/// One per live queue. Keep only the identity of the last save on the UI
/// thread, never a second copy of its tracks.
#[derive(Default)]
pub struct SessionCache {
    last: Option<LastSession>,
    ticket: u64,
    written: Arc<AtomicU64>,
}

enum Change {
    Whole(Session),
    Position(Bookmark),
}

pub struct SessionSave {
    change: Change,
    ticket: u64,
    written: Arc<AtomicU64>,
}

const SESSION_QUEUE_LIMIT: usize = 500;

fn session_path() -> PathBuf {
    data_dir().join("session.json")
}

impl Session {
    pub fn load() -> Option<Self> {
        Self::load_from(&session_path())
    }

    fn load_from(path: &Path) -> Option<Self> {
        let mut session = read_json::<Self>(path).filter(|s| s.index < s.queue.len())?;
        if !session.snapshot.is_empty()
            && let Some(place) =
                read_json_within::<Bookmark>(&path.with_extension("position.json"), 1024)
            && place.snapshot == session.snapshot
            && place.index < session.queue.len()
        {
            session.index = place.index;
            session.position = place.position;
            session.duration = place.duration;
        }
        Some(session)
    }

    /// The part of a queue `len` long that is kept: all of it, or the
    /// window around the track at `index` if it is long.
    pub fn window(len: usize, index: usize) -> Range<usize> {
        if len <= SESSION_QUEUE_LIMIT {
            return 0..len;
        }
        let start = index.saturating_sub(SESSION_QUEUE_LIMIT / 2);
        start..(start + SESSION_QUEUE_LIMIT).min(len)
    }

    fn capture(queue: &Queue<Track>, window: Range<usize>, place: &Bookmark) -> Self {
        let mut session = Self {
            queue: queue
                .items()
                .skip(window.start)
                .take(window.len())
                .cloned()
                .collect(),
            index: place.index,
            position: place.position,
            duration: place.duration,
            snapshot: place.snapshot.clone(),
            ..Self::default()
        };
        // Neither list of flags needs to scan beyond the saved window.
        for (offset, i) in window.enumerate() {
            if queue.is_recommended(i) {
                session.recommended.push(offset);
            }
            if queue.is_queued(i) {
                session.queued.push(offset);
            }
        }
        session
    }

    // Untidy or legacy saves still get rewritten whole on the next save.
    fn has_canonical_queue(&self, len: usize) -> bool {
        if len > SESSION_QUEUE_LIMIT {
            return false;
        }
        let valid = |indices: &[usize]| {
            let mut prev: Option<usize> = None;
            indices.iter().all(|&i| {
                let ok = i < len && prev.is_none_or(|p| i > p);
                prev = Some(i);
                ok
            })
        };
        valid(&self.recommended) && valid(&self.queued)
    }
}

impl SessionCache {
    /// Adopts a restored on-disk session so unchanged exits skip saving and advances write only the bookmark.
    /// Its `saved_len` tracks may already have moved into `queue`.
    pub fn adopt(
        &mut self,
        queue: &Queue<Track>,
        session: &Session,
        saved_len: usize,
        restored_position: f64,
    ) {
        if session.snapshot.is_empty()
            || queue.len() != saved_len
            || queue.current_index() != Some(session.index)
            || !session.has_canonical_queue(saved_len)
        {
            self.last = None;
            return;
        }
        // Keep the on-disk position so a newer episode place still saves as a tiny bookmark.
        let position = if (restored_position - session.position).abs() < f64::EPSILON {
            restored_position
        } else {
            session.position
        };
        self.last = Some(LastSession {
            revision: queue.session_revision(),
            queue_len: queue.len(),
            window: 0..queue.len(),
            place: Bookmark {
                snapshot: session.snapshot.clone(),
                index: session.index,
                position,
                duration: session.duration,
            },
        });
        self.ticket = self.written.load(Ordering::Acquire);
    }

    pub fn capture(
        &mut self,
        queue: &Queue<Track>,
        position: f64,
        duration: f64,
    ) -> Option<SessionSave> {
        self.capture_with(&SESSION_SAVES, queue, position, duration)
    }

    fn capture_with(
        &mut self,
        saves: &Saves,
        queue: &Queue<Track>,
        position: f64,
        duration: f64,
    ) -> Option<SessionSave> {
        let current = queue.current_index()?;
        let queue_len = queue.len();
        let revision = queue.session_revision();
        // A pending or failed save can't be a base, even if the queue is
        // unchanged. In particular, exit may overtake the background write.
        let saved = self.last.as_ref().filter(|last| {
            last.revision == revision
                && last.covers(current, queue_len)
                && self.written.load(Ordering::Acquire) == self.ticket
        });
        let window = saved.map_or_else(
            || Session::window(queue_len, current),
            |last| last.window.clone(),
        );
        let index = current - window.start;
        if saved.is_some_and(|last| {
            (last.place.index, last.place.position, last.place.duration)
                == (index, position, duration)
        }) {
            return None;
        }
        let place = Bookmark {
            snapshot: saved.map_or_else(new_id, |last| last.place.snapshot.clone()),
            index,
            position,
            duration,
        };
        let change = if saved.is_some() {
            Change::Position(place.clone())
        } else {
            Change::Whole(Session::capture(queue, window.clone(), &place))
        };
        self.last = Some(LastSession {
            revision,
            queue_len,
            window,
            place,
        });
        self.ticket = saves.ticket();
        Some(SessionSave {
            change,
            ticket: self.ticket,
            written: self.written.clone(),
        })
    }
}

impl SessionSave {
    pub fn save(self) {
        self.save_to(&session_path(), &SESSION_SAVES);
    }

    fn save_to(self, path: &Path, saves: &Saves) {
        saves.save_with(self.ticket, || {
            let ok = match &self.change {
                Change::Whole(session) => {
                    let saved = super::files::save_track_list(
                        path,
                        session,
                        session.queue.len(),
                        "the session",
                    );
                    if saved {
                        let _ = std::fs::remove_file(path.with_extension("position.json"));
                    }
                    saved
                }
                Change::Position(place) => save_json(
                    &path.with_extension("position.json"),
                    place,
                    "the playback position",
                ),
            };
            if ok {
                self.written.store(self.ticket, Ordering::Release);
            }
            ok
        });
    }
}

/// Synthetic playlist shared by the offline session and page benchmarks.
#[cfg(test)]
pub(super) fn sample_playlist(count: usize) -> Vec<Track> {
    use sha1::{Digest, Sha1};

    (0..count)
        .map(|n| {
            let id = format!("{:x}", Sha1::digest(n.to_le_bytes()));
            let album = n / 5;
            let artist = album % 37;
            Track {
                id: id[..11].into(),
                title: format!("Song {n} (live at the theatre)"),
                artists: vec![crate::api::ArtistRef {
                    name: format!("Artist {artist}"),
                    id: Some(format!("UC{artist:022}")),
                }],
                album: Some((format!("MPREb_{album:016}"), format!("Album {album}"))),
                duration: Some(180 + (n % 60) as u32),
                thumb: Some(format!("https://lh3.googleusercontent.com/{id}=w544-h544")),
                set_video_id: Some(format!("entry-{id}")),
                ..Default::default()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn only_an_acknowledged_unchanged_queue_can_resume_from_a_bookmark() {
        let dir = std::env::temp_dir().join(format!("lily-session-{}", new_id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("session.json");
        let bookmark = path.with_extension("position.json");
        let saves = Saves::new();
        let mut cache = SessionCache::default();
        let mut queue = Queue::new();
        queue.set(sample_playlist(4), 0, false);

        let pending = cache.capture_with(&saves, &queue, 1.0, 180.0).unwrap();
        let exit = cache.capture_with(&saves, &queue, 2.0, 180.0).unwrap();
        assert!(matches!(exit.change, Change::Whole(_)));
        exit.save_to(&path, &saves);
        pending.save_to(&path, &saves);
        assert_eq!(Session::load_from(&path).unwrap().position, 2.0);
        assert!(cache.capture_with(&saves, &queue, 2.0, 180.0).is_none());
        let original = fs::read(&path).unwrap();

        queue.advance(false);
        let next = cache.capture_with(&saves, &queue, 3.0, 190.0).unwrap();
        assert!(matches!(next.change, Change::Position(_)));
        next.save_to(&path, &saves);
        assert_eq!(fs::read(&path).unwrap(), original);
        let read = Session::load_from(&path).unwrap();
        assert_eq!((read.index, read.position, read.duration), (1, 3.0, 190.0));

        // Replacing a video in place deliberately leaves queue Undo valid.
        let undo = queue.revision();
        let id = queue.current().unwrap().id.clone();
        queue.replace(
            |t| t.id == id,
            &Track {
                id: "song".into(),
                ..Track::default()
            },
        );
        assert_eq!(queue.revision(), undo);
        let old_bookmark = fs::read(&bookmark).unwrap();
        let changed = cache.capture_with(&saves, &queue, 4.0, 192.0).unwrap();
        changed.save_to(&path, &saves);
        assert!(
            !bookmark.exists(),
            "stale bookmark removed once full session writes"
        );
        // Even if a crash leaves the old bookmark behind, its mismatched snapshot is ignored.
        fs::write(&bookmark, &old_bookmark).unwrap();
        let read = Session::load_from(&path).unwrap();
        assert_eq!(read.queue[1].id, "song");
        assert_eq!(read.position, 4.0, "ignore the old queue's bookmark");

        // A failed save is retried with the complete current state.
        let failed = cache.capture_with(&saves, &queue, 5.0, 192.0).unwrap();
        failed.save_to(&dir.join("missing/session.json"), &saves);
        let retry = cache.capture_with(&saves, &queue, 5.0, 192.0).unwrap();
        assert!(matches!(retry.change, Change::Whole(_)));
        retry.save_to(&path, &saves);
        fs::write(&bookmark, b"{").unwrap();
        assert_eq!(Session::load_from(&path).unwrap().position, 5.0);
        fs::remove_file(bookmark).unwrap();
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn saved_flags_and_window_follow_the_queue_without_changing_undo() {
        let mut queue = Queue::new();
        queue.set(vec![Track::default(); 1000], 600, false);
        let undo = queue.revision();
        let mut cache = SessionCache::default();
        let snapshot = |cache: &mut SessionCache, queue: &Queue<Track>| {
            let save = cache.capture(queue, 1.0, 180.0).unwrap();
            let Change::Whole(snapshot) = save.change else {
                panic!("expected a new queue");
            };
            save.written.store(save.ticket, Ordering::Release);
            snapshot
        };
        let initial = snapshot(&mut cache, &queue);
        assert_eq!((initial.index, initial.queue.len()), (250, 500));
        queue.mark_queued([10, 601]);
        assert_eq!(snapshot(&mut cache, &queue).queued, [251]);
        queue.mark_recommended([602, 900]);
        assert_eq!(snapshot(&mut cache, &queue).recommended, [252]);
        queue.advance(false);
        assert!(snapshot(&mut cache, &queue).queued.is_empty());
        // Advancing comfortably inside the 500-track window writes only a bookmark.
        queue.advance(false);
        let pos_only = cache.capture(&queue, 1.0, 180.0).unwrap();
        assert!(matches!(
            pos_only.change,
            Change::Position(ref place) if place.index == 251
        ));
        pos_only.written.store(pos_only.ticket, Ordering::Release);
        // Jumping within 125 of the right edge slides the window cleanly.
        queue.jump(726);
        assert_eq!(snapshot(&mut cache, &queue).index, 250, "window slid");
        assert_eq!(queue.revision(), undo);
    }

    #[test]
    fn startup_adopt_skips_unchanged_exit_and_uses_bookmark_on_advance() {
        let dir = std::env::temp_dir().join(format!("lily-session-adopt-{}", new_id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("session.json");
        let saves = Saves::new();

        let mut queue = Queue::new();
        queue.set(sample_playlist(5), 1, false);
        queue.mark_recommended([3]);
        queue.mark_queued([2]);

        let mut writer = SessionCache::default();
        writer
            .capture_with(&saves, &queue, 42.0, 180.0)
            .unwrap()
            .save_to(&path, &saves);
        let original = fs::read(&path).unwrap();

        let restored = Session::load_from(&path).unwrap();
        let mut live = Queue::new();
        live.set(restored.queue.clone(), restored.index, false);
        live.mark_recommended(restored.recommended.iter().copied());
        live.mark_queued(restored.queued.iter().copied());

        let mut cache = SessionCache::default();
        cache.adopt(&live, &restored, restored.queue.len(), 42.0);
        assert!(
            cache.capture_with(&saves, &live, 42.0, 180.0).is_none(),
            "unchanged exit skips rewriting session.json"
        );

        // Moving to a non-queued track writes only session.position.json.
        live.jump(3);
        let next = cache.capture_with(&saves, &live, 5.0, 200.0).unwrap();
        assert!(matches!(next.change, Change::Position(_)));
        next.save_to(&path, &saves);
        assert_eq!(fs::read(&path).unwrap(), original);
        let loaded = Session::load_from(&path).unwrap();
        assert_eq!(
            (loaded.index, loaded.position, loaded.duration),
            (3, 5.0, 200.0)
        );

        // An episode restored to a newer position writes only a tiny bookmark.
        let mut ep_cache = SessionCache::default();
        let fresh = Session::load_from(&path).unwrap();
        ep_cache.adopt(&live, &fresh, fresh.queue.len(), 95.0);
        let ep_save = ep_cache.capture_with(&saves, &live, 95.0, 200.0).unwrap();
        assert!(matches!(ep_save.change, Change::Position(_)));

        // Legacy session without a snapshot does not adopt and writes whole on first save.
        let legacy = Session {
            snapshot: String::new(),
            ..fresh
        };
        let mut legacy_cache = SessionCache::default();
        legacy_cache.adopt(&live, &legacy, legacy.queue.len(), 5.0);
        let upgraded = legacy_cache
            .capture_with(&saves, &live, 5.0, 200.0)
            .unwrap();
        assert!(matches!(upgraded.change, Change::Whole(_)));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn long_queue_window_uses_hysteresis_on_both_edges() {
        let saves = Saves::new();
        let mut queue = Queue::new();
        queue.set(vec![Track::default(); 1000], 500, false);
        let mut cache = SessionCache::default();

        // Initial window around 500 is 250..750 (margin = 125 -> safe range 375..=624).
        let first = cache.capture_with(&saves, &queue, 1.0, 180.0).unwrap();
        assert!(matches!(first.change, Change::Whole(_)));
        first.written.store(first.ticket, Ordering::Release);

        // Advancing up to 624 writes only Change::Position.
        for idx in 501..=624 {
            queue.jump(idx);
            let save = cache.capture_with(&saves, &queue, 2.0, 180.0).unwrap();
            assert!(
                matches!(save.change, Change::Position(ref p) if p.index == idx - 250),
                "index {idx} should stay inside 250..750"
            );
            save.written.store(save.ticket, Ordering::Release);
        }

        // Index 625 is within 125 of right edge 750 -> re-centres window to 375..875.
        queue.jump(625);
        let slid_right = cache.capture_with(&saves, &queue, 2.0, 180.0).unwrap();
        assert!(matches!(slid_right.change, Change::Whole(_)));
        slid_right
            .written
            .store(slid_right.ticket, Ordering::Release);

        // Jumping back to 500 stays inside 375..875 (500 - 375 = 125 >= margin).
        queue.jump(500);
        let left_ok = cache.capture_with(&saves, &queue, 2.0, 180.0).unwrap();
        assert!(matches!(left_ok.change, Change::Position(_)));
        left_ok.written.store(left_ok.ticket, Ordering::Release);

        // Index 499 is within 125 of left edge 375 -> re-centres window to 249..749.
        queue.jump(499);
        let slid_left = cache.capture_with(&saves, &queue, 2.0, 180.0).unwrap();
        assert!(matches!(slid_left.change, Change::Whole(_)));
        slid_left.written.store(slid_left.ticket, Ordering::Release);

        // Reaching index 0 pins left edge at 0, so advancing near 0 stays bookmark-only.
        queue.jump(0);
        let at_start = cache.capture_with(&saves, &queue, 2.0, 180.0).unwrap();
        assert!(matches!(at_start.change, Change::Whole(_)));
        at_start.written.store(at_start.ticket, Ordering::Release);
        queue.jump(10);
        let near_start = cache.capture_with(&saves, &queue, 2.0, 180.0).unwrap();
        assert!(matches!(near_start.change, Change::Position(_)));
    }

    #[test]
    #[ignore = "offline session save benchmark"]
    fn benchmark_session_saves() {
        use std::time::{Duration, Instant};

        let dir = std::env::temp_dir().join(format!("lily-bench-session-{}", new_id()));
        fs::create_dir(&dir).unwrap();
        let old_path = dir.join("old.json");
        let path = dir.join("session.json");
        let bookmark = path.with_extension("position.json");
        let mut queue = Queue::with_seed(1);
        queue.set(sample_playlist(SESSION_QUEUE_LIMIT), 0, false);
        let saves = Saves::new();
        let mut cache = SessionCache::default();
        let mut old = [Duration::ZERO; 15];
        let mut new = old;
        let mut old_ui = old;
        let mut new_ui = old;
        // Start both paths with a full save. Time subsequent song starts,
        // including the UI-thread copy, serialisation and atomic replacement.
        for i in 0..=old.len() {
            queue.jump(i);
            let position = 2.0;
            let duration = 180.0 + i as f64;
            let start = Instant::now();
            let full = Session {
                queue: queue.items().cloned().collect(),
                index: i,
                position,
                duration,
                recommended: queue.recommended().collect(),
                queued: queue.queued().collect(),
                ..Session::default()
            };
            let old_capture = start.elapsed();
            assert!(saves.save(saves.ticket(), &old_path, &full, "benchmark"));
            drop(full);
            let elapsed = start.elapsed();
            let start = Instant::now();
            let save = cache
                .capture_with(&saves, &queue, position, duration)
                .unwrap();
            let new_capture = start.elapsed();
            save.save_to(&path, &saves);
            let after = start.elapsed();
            if i > 0 {
                old[i - 1] = elapsed;
                new[i - 1] = after;
                old_ui[i - 1] = old_capture;
                new_ui[i - 1] = new_capture;
            }
        }
        for sample in [&mut old, &mut new, &mut old_ui, &mut new_ui] {
            sample.sort_unstable();
        }
        let mid = old.len() / 2;
        let before = fs::metadata(&old_path).unwrap().len();
        let after = fs::metadata(&bookmark).unwrap().len();
        assert_eq!(Session::load_from(&path).unwrap().index, old.len());
        let retained = fs::metadata(&path).unwrap().len() + after;
        assert!(after * 1000 < before);
        assert!(retained < before);
        eprintln!("500 tracks, stored full queue plus position: {before} -> {retained} bytes");
        eprintln!(
            "500 tracks, median of 15 song starts: UI capture {:?} -> {:?}, capture + atomic save {:?} -> {:?}, bytes written {before} -> {after}",
            old_ui[mid], new_ui[mid], old[mid], new[mid],
        );
        for file in [old_path, path, bookmark] {
            fs::remove_file(file).unwrap();
        }
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    #[ignore = "opt-in, read-only replay of the two local JSON snapshots"]
    fn benchmark_snapshot_sizes() {
        fn measure<T: Serialize + serde::de::DeserializeOwned>(
            name: &str,
            var: &str,
            count: impl Fn(&T) -> usize,
        ) {
            let Some(path) = std::env::var_os(var) else {
                return;
            };
            let value = read_json_within::<T>(Path::new(&path), 8 << 20)
                .expect("cannot read benchmark data");
            let plain = serde_json::to_vec(&value).unwrap();
            let rows = count(&value);
            let size = if rows < 32 {
                plain.len()
            } else {
                super::super::files::gzip_json(Vec::new(), &value)
                    .unwrap()
                    .len()
            };
            eprintln!(
                "{name}, {rows} tracks, plain {} -> {size} bytes",
                plain.len()
            );
        }
        measure::<Session>(
            "session (excluding new snapshot ID and bookmark)",
            "LILY_BENCH_SESSION",
            |s| s.queue.len(),
        );
        measure::<super::super::history::SavedHistory>("history", "LILY_BENCH_HISTORY", |h| {
            h.tracks.len()
        });
    }

    #[test]
    fn session_keeps_short_queues_whole_and_long_ones_around_the_track() {
        assert_eq!(Session::window(400, 350), 0..400);
        assert_eq!(Session::window(1000, 100), 0..500);
        assert_eq!(Session::window(1000, 600), 350..850);
        assert_eq!(Session::window(1000, 990), 740..1000);
    }

    #[test]
    fn session_keeps_queued_indices_and_reads_older_files_without_them() {
        let track = |id: &str| crate::api::Track {
            id: id.into(),
            ..Default::default()
        };
        let session = Session {
            queue: vec![track("a"), track("q"), track("b")],
            index: 0,
            position: 12.5,
            duration: 180.0,
            recommended: vec![2],
            queued: vec![1],
            ..Session::default()
        };
        let json = serde_json::to_string(&session).unwrap();
        let read: Session = serde_json::from_str(&json).unwrap();
        assert_eq!(read.queued, [1]);
        assert_eq!(read.recommended, [2]);

        let older = r#"{"queue":[{"id":"a"},{"id":"b"}],"index":0,"position":5.0,"duration":100.0,"recommended":[]}"#;
        let read: Session = serde_json::from_str(older).unwrap();
        assert!(read.queued.is_empty());
        assert_eq!(read.queue.len(), 2);
    }
}
