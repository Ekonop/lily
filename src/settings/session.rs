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

/// One per live queue. Keep only the identity of the last save on the UI
/// thread, never a second copy of its tracks.
#[derive(Default)]
pub struct SessionCache {
    last: Option<(u64, usize, Bookmark)>,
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
}

impl SessionCache {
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
        let index = queue.current_index()?;
        let window = Session::window(queue.len(), index);
        let index = index - window.start;
        let revision = queue.session_revision();
        // A pending or failed save can't be a base, even if the queue is
        // unchanged. In particular, exit may overtake the background write.
        let saved = self.last.as_ref().filter(|(rev, start, _)| {
            *rev == revision
                && *start == window.start
                && self.written.load(Ordering::Acquire) == self.ticket
        });
        if saved.is_some_and(|(_, _, p)| {
            (p.index, p.position, p.duration) == (index, position, duration)
        }) {
            return None;
        }
        let place = Bookmark {
            snapshot: saved.map_or_else(new_id, |(_, _, p)| p.snapshot.clone()),
            index,
            position,
            duration,
        };
        let start = window.start;
        let change = if saved.is_some() {
            Change::Position(place.clone())
        } else {
            Change::Whole(Session::capture(queue, window, &place))
        };
        self.last = Some((revision, start, place));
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
                    super::files::save_track_list(path, session, session.queue.len(), "the session")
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
        let changed = cache.capture_with(&saves, &queue, 4.0, 192.0).unwrap();
        changed.save_to(&path, &saves);
        assert!(bookmark.exists(), "the last bookmark can survive a crash");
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
        let mut snapshot = |queue: &Queue<Track>| {
            let save = cache.capture(queue, 1.0, 180.0).unwrap();
            let Change::Whole(snapshot) = save.change else {
                panic!("expected a new queue");
            };
            save.written.store(save.ticket, Ordering::Release);
            snapshot
        };
        let initial = snapshot(&queue);
        assert_eq!((initial.index, initial.queue.len()), (250, 500));
        queue.mark_queued([10, 601]);
        assert_eq!(snapshot(&queue).queued, [251]);
        queue.mark_recommended([602, 900]);
        assert_eq!(snapshot(&queue).recommended, [252]);
        queue.advance(false);
        assert!(snapshot(&queue).queued.is_empty());
        queue.advance(false);
        assert_eq!(snapshot(&queue).recommended, [250], "window slid");
        assert_eq!(queue.revision(), undo);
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
        measure::<crate::settings::History>("history", "LILY_BENCH_HISTORY", |h| {
            h.tracks().count()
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
