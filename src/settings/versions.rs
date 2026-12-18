//! Hand-picked song versions keyed by the original video ID, capped as an LRU.

use std::{
    collections::HashMap,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use super::{
    VERSIONS_SAVES, data_dir,
    files::{SaveHold, Store},
};
use crate::api::Track;

/// Oldest pick drops once full.
pub const LIMIT: usize = 500;
pub(super) const MOST_BYTES: u64 = 4 << 20;

static KEEP_FILE: SaveHold = SaveHold::new();

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Pick {
    /// Kept so opening the version sheet on a pick can revert to the original.
    original: Track,
    version: Track,
    /// Unix seconds when picked, for LRU eviction and tie-breaking reverse lookups.
    picked: i64,
}

/// Maps original video ID -> picked replacement `Track`, with O(1) reverse lookup.
#[derive(Debug, Default, Clone)]
pub struct Versions {
    picks: HashMap<String, Pick>,
    /// Reverse index: picked version ID -> winning original ID (newest `picked`, then largest key).
    by_version: HashMap<String, String>,
}

impl PartialEq for Versions {
    fn eq(&self, other: &Self) -> bool {
        self.picks == other.picks
    }
}

impl Serialize for Versions {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.picks.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Versions {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut picks = HashMap::new();
        super::read_map_each::<Pick, _>(deserializer, |id, pick| {
            if !id.is_empty() && pick.version.id != id {
                picks.insert(id, pick);
            }
        })?;
        if picks.len() > LIMIT {
            let mut by_age: Vec<(i64, String)> =
                picks.iter().map(|(k, v)| (v.picked, k.clone())).collect();
            by_age.sort_unstable();
            let drop_count = picks.len() - LIMIT;
            for (_, key) in by_age.into_iter().take(drop_count) {
                picks.remove(&key);
            }
        }
        let mut versions = Self {
            picks,
            by_version: HashMap::new(),
        };
        versions.rebuild_by_version();
        Ok(versions)
    }
}

fn path() -> PathBuf {
    data_dir().join("versions.json")
}

fn store() -> Store<'static> {
    Store::new(
        &KEEP_FILE,
        &VERSIONS_SAVES,
        MOST_BYTES,
        "versions.json",
        "the version picks",
    )
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// Which of the picks sharing a version wins: the newest, then the largest key.
fn rank<'a>(key: &'a str, pick: &Pick) -> (i64, &'a str) {
    (pick.picked, key)
}

impl Versions {
    pub fn load() -> Self {
        store().load(&path())
    }

    /// Whether the file found at load wouldn't read, so this holds none of it.
    pub fn is_held() -> bool {
        KEEP_FILE.is_held()
    }

    pub fn save(&self, ticket: u64) -> bool {
        store().save(ticket, &path(), self)
    }

    /// `save` for a backup the user chose to restore, which may replace a
    /// file the load couldn't read.
    pub fn save_restored(&self, ticket: u64) -> bool {
        store().save_restored(ticket, &path(), self)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.picks.len()
    }

    /// The version chosen to play in place of `original_id`, if any.
    pub fn version(&self, original_id: &str) -> Option<&Track> {
        self.picks.get(original_id).map(|p| &p.version)
    }

    fn winner_key(&self, picked_id: &str) -> Option<String> {
        self.picks
            .iter()
            .filter(|(_, p)| p.version.id == picked_id)
            .max_by_key(|&(k, p)| rank(k, p))
            .map(|(k, _)| k.clone())
    }

    fn rebuild_by_version(&mut self) {
        self.by_version.clear();
        for (orig_id, pick) in &self.picks {
            let replace = match self.by_version.get(&pick.version.id) {
                None => true,
                Some(prev_orig) => match self.picks.get(prev_orig) {
                    None => true,
                    Some(prev_pick) => rank(orig_id, pick) > rank(prev_orig, prev_pick),
                },
            };
            if replace {
                self.by_version
                    .insert(pick.version.id.clone(), orig_id.clone());
            }
        }
    }

    fn refresh_version(&mut self, picked_id: &str) {
        match self.winner_key(picked_id) {
            Some(orig) => {
                self.by_version.insert(picked_id.to_owned(), orig);
            }
            None => {
                self.by_version.remove(picked_id);
            }
        }
    }

    /// The original track `picked_id` stands in for; newest pick wins if two share it.
    pub fn original_of(&self, picked_id: &str) -> Option<&Track> {
        let orig_id = self.by_version.get(picked_id)?;
        self.picks.get(orig_id).map(|p| &p.original)
    }

    /// True if `id` is a hand-picked version, so automatic song-version swaps leave it alone.
    pub fn is_picked(&self, id: &str) -> bool {
        self.by_version.contains_key(id)
    }

    /// Returns `(original, active_version)` for `track`, or `(track, track)` with no pick.
    pub fn resolve<'a>(&'a self, track: &'a Track) -> (&'a Track, &'a Track) {
        let original = self.original_of(&track.id).unwrap_or(track);
        let version = self.version(&original.id).unwrap_or(original);
        (original, version)
    }

    /// Picks `version` for `original`; picking `original` itself reverts the choice.
    pub fn pick(&mut self, version: Track, original: Track) -> bool {
        self.pick_at(version, original, now_unix())
    }

    /// Like `pick`, with an explicit timestamp for deterministic LRU eviction.
    pub fn pick_at(&mut self, version: Track, original: Track, now: i64) -> bool {
        if version.id == original.id {
            if let Some(removed) = self.picks.remove(&original.id) {
                if self.by_version.get(&removed.version.id).map(String::as_str)
                    == Some(original.id.as_str())
                {
                    self.refresh_version(&removed.version.id);
                }
                return true;
            }
            return false;
        }
        let mut dirty_versions: Vec<String> = Vec::new();
        // Drop any pick owned by the target version so picks can never chain.
        if let Some(dropped) = self.picks.remove(&version.id) {
            dirty_versions.push(dropped.version.id);
        }
        // Collapse incoming 2-hop chains (X -> original -> version), dropping self-loops.
        if self.by_version.remove(&original.id).is_some() {
            self.picks.retain(|key, pick| {
                if pick.version.id != original.id {
                    return true;
                }
                if key == &version.id || pick.original.id == version.id {
                    return false;
                }
                pick.version = version.clone();
                true
            });
        }
        if !self.picks.contains_key(&original.id)
            && self.picks.len() >= LIMIT
            && let Some(oldest) = self
                .picks
                .iter()
                .min_by(|(ka, a), (kb, b)| a.picked.cmp(&b.picked).then_with(|| ka.cmp(kb)))
                .map(|(k, _)| k.clone())
            && let Some(evicted) = self.picks.remove(&oldest)
        {
            dirty_versions.push(evicted.version.id);
        }
        let orig_id = original.id.clone();
        let ver_id = version.id.clone();
        if let Some(prev) = self.picks.insert(
            orig_id,
            Pick {
                original,
                version,
                picked: now,
            },
        ) && prev.version.id != ver_id
        {
            dirty_versions.push(prev.version.id);
        }
        dirty_versions.push(ver_id);
        for vid in dirty_versions {
            self.refresh_version(&vid);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(id: &str) -> Track {
        Track {
            id: id.into(),
            title: format!("Song {id}"),
            ..Default::default()
        }
    }

    #[test]
    fn enforces_lru_limit_avoids_chains_and_reverses() {
        let mut versions = Versions::default();
        for i in 0..=LIMIT {
            versions.pick_at(song(&format!("p{i}")), song(&format!("o{i}")), i as i64);
        }
        assert_eq!(versions.len(), LIMIT);
        assert!(versions.version("o0").is_none(), "oldest evicted");
        assert_eq!(
            versions
                .version(&format!("o{LIMIT}"))
                .map(|t| t.id.as_str()),
            Some(format!("p{LIMIT}").as_str())
        );

        // Picking the original takes the pick back.
        assert!(versions.pick_at(song("o1"), song("o1"), 1000));
        assert!(versions.version("o1").is_none());
        assert!(!versions.pick_at(song("o1"), song("o1"), 1001));

        // Reverse lookup finds the original.
        assert_eq!(
            versions.original_of("p2").map(|t| t.id.as_str()),
            Some("o2")
        );
        assert!(versions.is_picked("p2"));
        let picked = song("p2");
        let (orig, active) = versions.resolve(&picked);
        assert_eq!((orig.id.as_str(), active.id.as_str()), ("o2", "p2"));

        // Picking o3 as the version for d drops o3's own pick so it never chains.
        versions.pick_at(song("o3"), song("d"), 2000);
        assert!(versions.version("o3").is_none());
        assert_eq!(versions.version("d").map(|t| t.id.as_str()), Some("o3"));

        // Newest pick wins when two originals share the same picked version.
        versions.pick_at(song("shared"), song("x"), 10_000);
        versions.pick_at(song("shared"), song("y"), 10_001);
        assert_eq!(
            versions.original_of("shared").map(|t| t.id.as_str()),
            Some("y")
        );
    }

    #[test]
    fn corrupt_pick_drops_only_itself() {
        let mut versions = Versions::default();
        versions.pick_at(song("p"), song("o"), 42);
        let mut map = serde_json::to_value(&versions).unwrap();
        map.as_object_mut()
            .unwrap()
            .insert("bad".into(), serde_json::json!({"original": 1}));
        let read: Versions = serde_json::from_value(map).unwrap();
        assert_eq!(read.version("o").map(|t| t.id.as_str()), Some("p"));
        assert!(read.version("bad").is_none());
    }

    #[test]
    fn collapses_incoming_chains_and_avoids_self_loops() {
        let mut versions = Versions::default();
        assert!(versions.pick_at(song("b"), song("a"), 10));
        assert!(versions.pick_at(song("c"), song("b"), 20));
        assert_eq!(versions.version("a").map(|t| t.id.as_str()), Some("c"));
        assert_eq!(versions.version("b").map(|t| t.id.as_str()), Some("c"));
        assert_eq!(versions.len(), 2);

        // Picking B -> A after A -> B clears A's pick (no self-loop) and keeps B -> A.
        let mut cycle = Versions::default();
        assert!(cycle.pick_at(song("b"), song("a"), 10));
        assert!(cycle.pick_at(song("a"), song("b"), 20));
        assert!(cycle.version("a").is_none());
        assert_eq!(cycle.version("b").map(|t| t.id.as_str()), Some("a"));
        assert_eq!(cycle.len(), 1);
    }

    #[test]
    fn hold_blocks_saves_until_save_restored_and_rejects_non_objects() {
        assert!(serde_json::from_str::<Versions>(r#""nope""#).is_err());
        assert!(serde_json::from_str::<Versions>("[]").is_err());
        assert!(serde_json::from_str::<Versions>("123").is_err());
        assert!(serde_json::from_str::<Versions>("null").is_err());

        let dir = std::env::temp_dir().join(format!("lily-versions-hold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("versions.json");
        std::fs::create_dir_all(&file).unwrap();
        let hold = SaveHold::new();
        let saves = crate::settings::Saves::new();
        let test_store = Store::new(
            &hold,
            &saves,
            MOST_BYTES,
            "versions.json",
            "the version picks",
        );

        let loaded: Versions = test_store.load(&file);
        assert_eq!(loaded, Versions::default());
        assert!(hold.is_held());

        // swap in an existing file to verify normal saves never clobber an unloaded file
        std::fs::remove_dir(&file).unwrap();
        let mut on_disk = Versions::default();
        on_disk.pick_at(song("p_orig"), song("o_orig"), 10);
        std::fs::write(&file, serde_json::to_vec(&on_disk).unwrap()).unwrap();

        assert!(!test_store.save(saves.ticket(), &file, &Versions::default()));
        assert!(hold.is_held());
        assert_eq!(
            crate::settings::read_json::<Versions>(&file).as_ref(),
            Some(&on_disk)
        );

        let mut restored = Versions::default();
        restored.pick_at(song("p_new"), song("o_new"), 20);
        assert!(test_store.save_restored(saves.ticket(), &file, &restored));
        assert!(!hold.is_held());
        assert_eq!(
            crate::settings::read_json::<Versions>(&file).as_ref(),
            Some(&restored)
        );

        // corrupt file is moved aside instead of holding future saves
        std::fs::write(&file, "{broken").unwrap();
        let after_corrupt: Versions = test_store.load(&file);
        assert_eq!(after_corrupt, Versions::default());
        assert!(!hold.is_held());
        assert!(!file.exists());
        let set_aside = std::fs::read_dir(&dir).unwrap().flatten().any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("versions.unreadable-")
        });
        assert!(set_aside);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
