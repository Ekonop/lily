//! Where podcast episodes and long tracks were left, which episodes are
//! finished, and each show's speed.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::{
    EPISODES_SAVES, data_dir, deserialize_each_vec, deserialize_object,
    files::{SaveHold, Store},
};
use crate::{
    api::Track,
    audio::{MAX_SPEED, MIN_SPEED},
    lru::LruCache,
};

const PLACES_LIMIT: usize = 200;
const SPEEDS_LIMIT: usize = 100;
/// Well past a long show's back catalogue so Hide listened keeps it hidden.
const LISTENED_LIMIT: usize = 2000;
pub(super) const MOST_BYTES: u64 = 4 << 20;

static KEEP_FILE: SaveHold = SaveHold::new();
/// Left nearer the start than this, or nearer the end than `END_SECS`, an
/// episode starts over.
const START_SECS: f64 = 10.0;
const END_SECS: f64 = 30.0;
/// Cap saved positions and lengths at a day so corrupt backups never break seeking.
const MAX_SECS: f64 = 86_400.0;
/// Tracks this long keep their place as episodes do.
const LONG_SECS: f64 = 20.0 * 60.0;

#[derive(Debug, Clone, PartialEq, Deserialize)]
struct Kept<T> {
    id: String,
    value: T,
}

/// Saved episode playback position with optional total length for progress bars.
#[derive(Debug, Clone, PartialEq, Deserialize)]
struct PlaceEntry {
    id: String,
    value: f64,
    #[serde(default)]
    length: Option<f64>,
}

#[derive(Serialize)]
struct PlaceRef<'a> {
    id: &'a str,
    value: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    length: Option<f64>,
}

#[derive(Serialize)]
struct KeptRef<'a, T> {
    id: &'a str,
    value: T,
}

/// Backed by O(1) LRU caches; serialized newest first. Kept in memory until `save`, as History is.
#[derive(Debug, Clone)]
pub struct Episodes {
    /// By episode, in seconds, with episode length when known.
    places: LruCache<String, (f64, Option<f64>)>,
    /// By show.
    speeds: LruCache<String, f32>,
    /// Episode IDs finished or marked listened.
    listened: LruCache<String, ()>,
    revision: u64,
    saved: u64,
}

impl Default for Episodes {
    fn default() -> Self {
        Self {
            places: LruCache::new(PLACES_LIMIT),
            speeds: LruCache::new(SPEEDS_LIMIT),
            listened: LruCache::new(LISTENED_LIMIT),
            revision: 0,
            saved: 0,
        }
    }
}

impl Serialize for Episodes {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let has_listened = !self.listened.is_empty();
        let mut st = serializer.serialize_struct("Episodes", if has_listened { 3 } else { 2 })?;
        let places: Vec<PlaceRef<'_>> = self
            .places
            .rev_iter()
            .map(|(id, &(value, length))| PlaceRef { id, value, length })
            .collect();
        let speeds: Vec<KeptRef<'_, f32>> = self
            .speeds
            .rev_iter()
            .map(|(id, &value)| KeptRef { id, value })
            .collect();
        st.serialize_field("places", &places)?;
        st.serialize_field("speeds", &speeds)?;
        if has_listened {
            let listened: Vec<&str> = self
                .listened
                .rev_iter()
                .map(|(id, _)| id.as_str())
                .collect();
            st.serialize_field("listened", &listened)?;
        }
        st.end()
    }
}

impl PartialEq for Episodes {
    // ignores revision tracking so loaded and mutated copies with equal data match
    fn eq(&self, other: &Self) -> bool {
        self.places == other.places
            && self.speeds == other.speeds
            && self.listened == other.listened
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Stored {
    #[serde(deserialize_with = "deserialize_each_vec")]
    places: Vec<PlaceEntry>,
    #[serde(deserialize_with = "deserialize_each_vec")]
    speeds: Vec<Kept<f32>>,
    #[serde(deserialize_with = "deserialize_each_vec")]
    listened: Vec<String>,
}

impl<'de> Deserialize<'de> for Episodes {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserialize_object(deserializer).map(Self::from_stored)
    }
}

fn episodes_path() -> PathBuf {
    data_dir().join("episodes.json")
}

fn store() -> Store<'static> {
    Store::new(
        &KEEP_FILE,
        &EPISODES_SAVES,
        MOST_BYTES,
        "episodes.json",
        "the episodes' places",
    )
}

/// Updates `id` at MRU tail with `value`, or drops it for `None`; returns whether anything changed.
fn set_lru<V: PartialEq>(cache: &mut LruCache<String, V>, id: &str, value: Option<V>) -> bool {
    match value {
        None => cache.remove(id).is_some(),
        Some(v) => match cache.update_existing(id, v) {
            Ok(changed) => changed,
            Err(v) => {
                cache.set(id.to_owned(), v);
                true
            }
        },
    }
}

impl Episodes {
    /// Reads each entry on its own oldest-first so hand edits bring in no
    /// duplicates, out-of-range speeds, or bad places.
    pub fn load() -> Self {
        store().load(&episodes_path())
    }

    /// Whether the file found at load wouldn't read, so this holds none of it.
    pub fn is_held() -> bool {
        KEEP_FILE.is_held()
    }

    fn from_stored(stored: Stored) -> Self {
        let mut episodes = Self::default();
        for PlaceEntry { id, value, length } in stored.places.into_iter().rev() {
            if value.is_finite() && (START_SECS..=MAX_SECS).contains(&value) {
                let len = length.filter(|l| l.is_finite() && *l > 0.0 && *l <= MAX_SECS);
                set_lru(&mut episodes.places, &id, Some((value, len)));
            }
        }
        for Kept { id, value } in stored.speeds.into_iter().rev() {
            if value.is_finite() {
                let speed = value.clamp(MIN_SPEED, MAX_SPEED);
                set_lru(&mut episodes.speeds, &id, Some(speed));
            }
        }
        for id in stored.listened.into_iter().rev() {
            if !id.is_empty() {
                set_lru(&mut episodes.listened, &id, Some(()));
            }
        }
        episodes
    }

    /// Whether `track`, `length` seconds long as far as the player knows, keeps its place.
    pub fn keeps(track: &Track, length: f64) -> bool {
        track.is_episode() || length.max(track.seconds()) >= LONG_SECS
    }

    pub fn place(&self, id: &str) -> Option<f64> {
        self.places.peek(id).map(|&(value, _)| value)
    }

    #[cfg(test)]
    pub fn length(&self, id: &str) -> Option<f64> {
        self.places.peek(id).and_then(|&(_, length)| length)
    }

    /// Fraction through episode `id` (`0.0..=1.0`), or `None` without a saved place and length.
    #[cfg(test)]
    pub fn progress(&self, id: &str) -> Option<f32> {
        self.progress_with_duration(id, None)
    }

    /// Like `progress`, falling back to a row's `duration` for legacy entries lacking `length`.
    pub fn progress_with_duration(&self, id: &str, duration: Option<u32>) -> Option<f32> {
        let &(value, length) = self.places.peek(id)?;
        let len = length.or_else(|| duration.filter(|&d| d > 0).map(f64::from))?;
        (len > 0.0).then(|| (value / len).clamp(0.0, 1.0) as f32)
    }

    pub fn is_listened(&self, id: &str) -> bool {
        self.listened.peek(id).is_some()
    }

    /// Episode IDs marked listened, newest first.
    #[cfg(test)]
    pub fn listened(&self) -> Vec<&str> {
        self.listened
            .rev_iter()
            .map(|(id, _)| id.as_str())
            .collect()
    }

    /// Marks `id` listened or unlistened, forgetting any saved place either way.
    pub fn set_listened(&mut self, id: &str, on: bool) -> bool {
        let place_changed = set_lru(&mut self.places, id, None);
        let mark_changed = set_lru(&mut self.listened, id, on.then_some(()));
        let changed = place_changed || mark_changed;
        self.revision += u64::from(changed);
        changed
    }

    /// Keeps where `id` got to; reaching within `END_SECS` of a known length (its last
    /// second at `END_SECS` or less) forgets its place and, for an episode, marks it listened.
    pub fn leave(&mut self, id: &str, position: f64, length: f64, episode: bool) -> bool {
        if !position.is_finite() || !(0.0..=MAX_SECS).contains(&position) {
            return false;
        }
        let length = if length.is_finite() && length > 0.0 && length <= MAX_SECS {
            length
        } else {
            0.0
        };
        let tail = if length > END_SECS { END_SECS } else { 1.0 };
        // One shorter than `START_SECS` still ends, in its last second.
        let ended =
            length > 1.0 && position >= START_SECS.min(length - 1.0) && position > length - tail;
        let marked = if episode && ended && !self.is_listened(id) {
            set_lru(&mut self.listened, id, Some(()))
        } else {
            false
        };
        let kept = (position >= START_SECS && !ended).then(|| {
            let len = (length > 0.0).then_some(length);
            (position, len)
        });
        let place_changed = set_lru(&mut self.places, id, kept);
        let changed = place_changed || marked;
        self.revision += u64::from(changed);
        changed
    }

    pub fn speed(&self, show: &str) -> Option<f32> {
        self.speeds.peek(show).copied()
    }

    /// `None` leaves the show to Settings' speed. Returns whether it changed.
    pub fn set_speed(&mut self, show: &str, speed: Option<f32>) -> bool {
        let changed = set_lru(&mut self.speeds, show, speed);
        self.revision += u64::from(changed);
        changed
    }

    /// A copy to save and the revision it holds, if not yet known to be saved.
    pub fn unsaved(&self) -> Option<(Self, u64)> {
        (self.revision != self.saved).then(|| (self.clone(), self.revision))
    }

    /// Records that a copy from `unsaved` was written.
    pub fn saved_up_to(&mut self, revision: u64) {
        self.saved = self.saved.max(revision);
    }

    /// Swaps in a restored copy, unsaved until a save writes it again, and
    /// numbered past any revision a save still in flight could report.
    pub fn replace(&mut self, restored: Self) {
        let saved = self.revision.max(self.saved);
        *self = Self {
            revision: saved + 1,
            saved,
            ..restored
        };
    }

    /// Returns whether it was saved.
    pub fn save(&self, ticket: u64) -> bool {
        store().save(ticket, &episodes_path(), self)
    }

    /// `save` for a backup the user chose to restore, which may replace a
    /// file the load couldn't read.
    pub fn save_restored(&self, ticket: u64) -> bool {
        store().save_restored(ticket, &episodes_path(), self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_places_only_between_the_start_and_the_end() {
        let mut episodes = Episodes::default();
        episodes.leave("a", 95.0, 600.0, true);
        assert_eq!(episodes.place("a"), Some(95.0));
        assert_eq!(episodes.length("a"), Some(600.0));
        assert!((episodes.progress("a").unwrap() - 95.0 / 600.0).abs() < 1e-6);

        episodes.leave("a", 4.0, 600.0, true);
        assert_eq!(episodes.place("a"), None, "barely begun");
        assert!(!episodes.is_listened("a"));

        episodes.leave("a", 580.0, 600.0, true);
        assert_eq!(episodes.place("a"), None, "all but over");
        assert!(episodes.is_listened("a"), "reaching the end marks listened");

        episodes.leave("a", 580.0, 0.0, true);
        assert_eq!(episodes.place("a"), Some(580.0), "its length unknown");
        assert_eq!(episodes.progress("a"), None);
        assert!(
            episodes.is_listened("a"),
            "replaying keeps the listened mark"
        );

        let revision = episodes.revision;
        assert!(
            !episodes.leave("a", 580.0, 0.0, true),
            "the same place again"
        );
        assert_eq!(episodes.revision, revision);
        assert!(episodes.unsaved().is_some());
        episodes.saved_up_to(revision);
        assert!(episodes.unsaved().is_none());
    }

    #[test]
    fn short_trailer_is_not_marked_listened_on_first_tick() {
        let mut episodes = Episodes::default();
        assert!(!episodes.leave("trailer", 0.5, 20.0, true));
        assert!(!episodes.is_listened("trailer"));
        assert_eq!(episodes.place("trailer"), None);

        assert!(episodes.leave("trailer", 15.0, 20.0, true));
        assert!(!episodes.is_listened("trailer"));
        assert_eq!(episodes.place("trailer"), Some(15.0));

        // Past `length - END_SECS` but still under `START_SECS`.
        assert!(!episodes.leave("short", 6.0, 35.0, true));
        assert!(!episodes.is_listened("short"));

        // A full-length episode near its end still marks listened.
        assert!(episodes.leave("full", 580.0, 600.0, true));
        assert!(episodes.is_listened("full"));
        assert_eq!(episodes.place("full"), None);

        // One of 30 s or less ends only in its last second.
        assert!(episodes.leave("brief", 15.0, 25.0, true));
        assert_eq!(episodes.place("brief"), Some(15.0));
        assert!(!episodes.is_listened("brief"));
        assert!(episodes.leave("brief", 24.5, 25.0, true));
        assert_eq!(episodes.place("brief"), None);
        assert!(episodes.is_listened("brief"));

        // One shorter than `START_SECS` ends in its last second too.
        assert!(!episodes.leave("clip", 0.5, 6.0, true));
        assert!(!episodes.is_listened("clip"));
        assert!(episodes.leave("clip", 5.5, 6.0, true));
        assert!(episodes.is_listened("clip"));
        assert!(
            !episodes.leave("blip", 0.0, 0.5, true),
            "not on its first tick"
        );
    }

    #[test]
    fn long_tracks_keep_their_place_but_are_never_marked_listened() {
        let song = |secs| Track {
            duration: Some(secs),
            ..Default::default()
        };
        assert!(!Episodes::keeps(&song(1199), 0.0));
        assert!(Episodes::keeps(&song(1200), 0.0));
        assert!(Episodes::keeps(&song(0), 1500.0), "the player's length");
        assert!(!Episodes::keeps(&song(0), 0.0));

        let mut places = Episodes::default();
        assert!(places.leave("mix", 900.0, 3600.0, false));
        assert_eq!(places.place("mix"), Some(900.0));
        assert!(places.leave("mix", 3590.0, 3600.0, false));
        assert_eq!(places.place("mix"), None, "all but over");
        assert!(!places.is_listened("mix"), "only episodes are");
    }

    #[test]
    fn set_listened_clears_place_and_tracks_revision() {
        let mut episodes = Episodes::default();
        episodes.leave("ep", 900.0, 1800.0, true);
        assert_eq!(episodes.progress("ep"), Some(0.5));
        assert!(episodes.set_listened("ep", true));
        assert!(episodes.is_listened("ep"));
        assert_eq!(episodes.place("ep"), None, "marking listened clears place");
        assert!(!episodes.set_listened("ep", true), "already listened first");

        episodes.leave("ep", 300.0, 1800.0, true);
        assert!(episodes.set_listened("ep", false));
        assert!(!episodes.is_listened("ep"));
        assert_eq!(episodes.place("ep"), None, "unmarking also resets place");
        assert!(!episodes.set_listened("ep", false));
    }

    #[test]
    fn keeps_the_newest_within_their_limits() {
        let mut episodes = Episodes::default();
        for n in 0..=PLACES_LIMIT {
            episodes.leave(&format!("e{n}"), 60.0, 0.0, true);
        }
        assert_eq!(episodes.place("e0"), None, "the oldest went");
        assert_eq!(episodes.place("e1"), Some(60.0));
        for n in 0..=SPEEDS_LIMIT {
            episodes.set_speed(&format!("PL{n}"), Some(1.2));
        }
        assert_eq!(episodes.speed("PL0"), None);
        assert_eq!(episodes.speed("PL1"), Some(1.2));
        assert!(!episodes.set_speed(&format!("PL{SPEEDS_LIMIT}"), Some(1.2)));
        assert!(episodes.set_speed("PL1", Some(1.2)), "moved first");
        assert!(episodes.set_speed("PL1", None));
        assert_eq!(episodes.speed("PL1"), None, "Settings' again");

        for n in 0..=LISTENED_LIMIT {
            episodes.set_listened(&format!("l{n}"), true);
        }
        assert_eq!(episodes.listened().len(), LISTENED_LIMIT);
        assert!(!episodes.is_listened("l0"), "oldest listened evicted");
        assert!(episodes.is_listened("l1"));
        assert!(episodes.is_listened(&format!("l{LISTENED_LIMIT}")));
    }

    #[test]
    fn reads_back_what_it_saved_and_migrates_legacy_bare_f64_entries() {
        let mut episodes = Episodes::default();
        episodes.leave("old", 30.0, 0.0, true);
        episodes.leave("new", 40.0, 400.0, true);
        episodes.set_speed("PLshow", Some(1.3));
        episodes.set_listened("done", true);
        let json = serde_json::to_value(&episodes).unwrap();
        let read = Episodes::from_stored(serde_json::from_value(json).unwrap());
        assert_eq!(read.places, episodes.places, "newest first still");
        assert_eq!(read.speeds, episodes.speeds);
        assert_eq!(read.listened, episodes.listened);
        assert_eq!(read.progress("new"), Some(0.1));
        assert!(read.unsaved().is_none(), "nothing new to save");

        // Legacy episodes.json without `length` or `listened`.
        let stored = serde_json::from_value(serde_json::json!({
            "places": [{"id": "a", "value": 3.0}, {"id": "b"}, {"id": "c", "value": 70.0}],
            "speeds": [{"id": "PLfast", "value": 9.0}],
        }))
        .unwrap();
        let read = Episodes::from_stored(stored);
        assert_eq!((read.place("a"), read.place("c")), (None, Some(70.0)));
        assert_eq!(read.progress("c"), None);
        assert_eq!(read.progress_with_duration("c", Some(140)), Some(0.5));
        assert!(!read.is_listened("c"));
        assert_eq!(read.speed("PLfast"), Some(MAX_SPEED));
    }

    #[test]
    fn round_trips_serde_ignoring_revision_and_rejects_bad_payloads() {
        let mut episodes = Episodes::default();
        episodes.leave("ep1", 125.0, 900.0, true);
        episodes.set_speed("PLshow", Some(1.5));
        episodes.set_listened("done1", true);
        assert!(episodes.unsaved().is_some());

        let json = serde_json::to_string(&episodes).unwrap();
        let reloaded: Episodes = serde_json::from_str(&json).unwrap();
        assert!(reloaded.unsaved().is_none());
        assert_eq!(reloaded, episodes, "PartialEq ignores revision and saved");

        // unknown fields are skipped cleanly for forward compatibility
        let with_unknown: Episodes = serde_json::from_str(r#"{"future":[1]}"#).unwrap();
        assert_eq!(with_unknown, Episodes::default());

        assert!(serde_json::from_str::<Episodes>(r#""nope""#).is_err());
        assert!(serde_json::from_str::<Episodes>("[]").is_err());
        assert!(serde_json::from_str::<Episodes>("123").is_err());
        assert!(serde_json::from_str::<Episodes>("null").is_err());
        assert!(serde_json::from_str::<Episodes>(r#"{"places":"nope"}"#).is_err());
    }

    #[test]
    fn a_late_save_of_the_old_copy_cannot_pass_a_restored_change_as_saved() {
        let mut live = Episodes::default();
        for n in 0..5 {
            live.set_listened(&format!("old{n}"), true);
        }
        let (_, in_flight) = live.unsaved().unwrap();

        live.replace(Episodes::default());
        live.saved_up_to(in_flight);
        assert!(live.unsaved().is_some(), "the restored copy is saved again");
        for n in 0..5 {
            live.set_listened(&format!("new{n}"), true);
            assert!(live.unsaved().is_some(), "edit {n} after the restore");
        }
    }

    #[test]
    fn hold_blocks_saves_until_save_restored_lifts_it() {
        let dir = std::env::temp_dir().join(format!("lily-episodes-hold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("episodes.json");
        std::fs::create_dir_all(&file).unwrap();
        let hold = SaveHold::new();
        let saves = crate::settings::Saves::new();
        let test_store = Store::new(
            &hold,
            &saves,
            MOST_BYTES,
            "episodes.json",
            "the episodes' places",
        );

        let loaded: Episodes = test_store.load(&file);
        assert_eq!(loaded, Episodes::default());
        assert!(hold.is_held());

        // swap in an existing file to verify normal saves never overwrite an unloaded file
        std::fs::remove_dir(&file).unwrap();
        let mut on_disk = Episodes::default();
        on_disk.leave("orig", 60.0, 600.0, true);
        std::fs::write(&file, serde_json::to_vec(&on_disk).unwrap()).unwrap();

        assert!(!test_store.save(saves.ticket(), &file, &Episodes::default()));
        assert!(hold.is_held());
        assert_eq!(
            crate::settings::read_json::<Episodes>(&file).as_ref(),
            Some(&on_disk)
        );

        let mut restored = Episodes::default();
        restored.set_speed("PLrestored", Some(1.25));
        restored.set_listened("ep_restored", true);
        assert!(test_store.save_restored(saves.ticket(), &file, &restored));
        assert!(!hold.is_held());
        assert_eq!(
            crate::settings::read_json::<Episodes>(&file).as_ref(),
            Some(&restored)
        );

        // corrupt file is moved aside instead of holding future saves
        std::fs::write(&file, "{broken").unwrap();
        let after_corrupt: Episodes = test_store.load(&file);
        assert_eq!(after_corrupt, Episodes::default());
        assert!(!hold.is_held());
        assert!(!file.exists());
        let set_aside = std::fs::read_dir(&dir).unwrap().flatten().any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("episodes.unreadable-")
        });
        assert!(set_aside);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_huge_negative_and_non_finite_positions_and_lengths() {
        let stored = serde_json::from_value(serde_json::json!({
            "places": [
                {"id": "far", "value": 1e20, "length": 600.0},
                {"id": "neg", "value": -5.0, "length": 600.0},
                {"id": "over_len", "value": 600.0, "length": 1e20},
                {"id": "neg_len", "value": 300.0, "length": -10.0},
                {"id": "ok", "value": 600.0, "length": 3600.0}
            ],
            "speeds": []
        }))
        .unwrap();
        let read = Episodes::from_stored(stored);
        assert_eq!(read.place("far"), None);
        assert_eq!(read.place("neg"), None);
        assert_eq!(read.place("over_len"), Some(600.0));
        assert_eq!(read.length("over_len"), None);
        assert_eq!(read.place("neg_len"), Some(300.0));
        assert_eq!(read.length("neg_len"), None);
        assert_eq!(read.place("ok"), Some(600.0));
        assert_eq!(read.length("ok"), Some(3600.0));

        let mut episodes = Episodes::default();
        assert!(!episodes.leave("far", 1e20, 600.0, true));
        assert!(!episodes.leave("neg", -1.0, 600.0, true));
        assert!(!episodes.leave("nan", f64::NAN, 600.0, true));
        assert!(!episodes.leave("inf", f64::INFINITY, 600.0, true));
        assert!(episodes.place("far").is_none() && !episodes.is_listened("far"));
        assert!(episodes.place("nan").is_none() && !episodes.is_listened("nan"));

        assert!(episodes.leave("huge_len", 120.0, 1e20, true));
        assert_eq!(episodes.place("huge_len"), Some(120.0));
        assert_eq!(episodes.length("huge_len"), None);
        assert!(episodes.leave("nan_len", 120.0, f64::NAN, true));
        assert_eq!(episodes.length("nan_len"), None);
    }
}
