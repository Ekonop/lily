//! Manual song-match overrides for local audio files, kept in `local_matches.json`
//! so re-matched or cleared files stay that way across scans and launches.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use super::{LOCAL_MATCHES_SAVES, data_dir, read_json_within};

/// A YouTube song bound by hand to a local file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManualMatch {
    pub video_id: String,
    pub title: String,
    pub artist: String,
}

/// Either a song chosen by hand or a cleared auto-match that never matches again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum MatchOverride {
    Matched(ManualMatch),
    Unmatched,
}

const MAX_FILE_BYTES: u64 = 4 << 20;

fn matches_path() -> PathBuf {
    data_dir().join("local_matches.json")
}

/// Normalises Windows paths (case, slashes, verbatim prefix, trailing slash) so
/// overrides match across folder re-adds and file dialogs.
fn normalise_path(path: &str) -> String {
    let mut s = path.replace('/', "\\").to_lowercase();
    if let Some(rest) = s.strip_prefix(r"\\?\unc\") {
        s = format!(r"\\{rest}");
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        s = rest.to_owned();
    }
    let len = s.trim_end_matches('\\').len();
    s.truncate(len);
    s
}

/// Manual match overrides keyed by normalised local file path.
#[derive(Debug, Default, Clone)]
pub struct LocalMatches {
    overrides: HashMap<String, MatchOverride>,
    revision: u64,
    saved: u64,
}

impl<'de> Deserialize<'de> for LocalMatches {
    // Streams overrides entry by entry so a bad line drops only itself.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut overrides = HashMap::new();
        super::read_map_each::<MatchOverride, _>(deserializer, |file, entry| {
            let key = normalise_path(&file);
            if key.is_empty() {
                return;
            }
            if let MatchOverride::Matched(matched) = &entry
                && !crate::api::is_video_id(&matched.video_id)
            {
                return;
            }
            overrides.insert(key, entry);
        })?;
        Ok(Self {
            overrides,
            revision: 0,
            saved: 0,
        })
    }
}

impl LocalMatches {
    pub fn load() -> Self {
        Self::load_from(&matches_path())
    }

    /// Reads valid overrides entry by entry so a bad line never drops the rest.
    pub fn load_from(path: &Path) -> Self {
        read_json_within(path, MAX_FILE_BYTES).unwrap_or_default()
    }

    pub fn get(&self, path: &str) -> Option<&MatchOverride> {
        if self.overrides.is_empty() {
            return None;
        }
        self.overrides.get(&normalise_path(path))
    }
}

impl LocalMatches {
    /// True if any manual override still matches `video_id`.
    pub fn has_video_id(&self, video_id: &str) -> bool {
        self.overrides
            .values()
            .any(|entry| matches!(entry, MatchOverride::Matched(m) if m.video_id == video_id))
    }

    #[cfg(test)]
    pub fn is_unmatched(&self, path: &str) -> bool {
        matches!(self.get(path), Some(MatchOverride::Unmatched))
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.overrides.is_empty()
    }

    /// Binds `path` to `matched`; returns whether anything changed.
    pub fn set_match(&mut self, path: impl Into<String>, matched: ManualMatch) -> bool {
        if !crate::api::is_video_id(&matched.video_id) {
            return false;
        }
        self.set(path.into(), MatchOverride::Matched(matched))
    }

    /// Marks `path` unmatched so auto-matching never binds it to a wrong song.
    pub fn set_unmatched(&mut self, path: impl Into<String>) -> bool {
        self.set(path.into(), MatchOverride::Unmatched)
    }

    /// Drops any manual override for `path`, letting auto-matching run again.
    pub fn clear(&mut self, path: &str) -> bool {
        if self.overrides.is_empty() || self.overrides.remove(&normalise_path(path)).is_none() {
            return false;
        }
        self.revision += 1;
        true
    }

    fn set(&mut self, path: String, entry: MatchOverride) -> bool {
        let key = normalise_path(&path);
        if key.is_empty() || self.overrides.get(&key) == Some(&entry) {
            return false;
        }
        self.overrides.insert(key, entry);
        self.revision += 1;
        true
    }

    /// A copy to save and its revision, if anything changed since the last write.
    pub fn unsaved(&self) -> Option<(Self, u64)> {
        (self.revision != self.saved).then(|| {
            let copy = Self {
                overrides: self.overrides.clone(),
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
        LOCAL_MATCHES_SAVES.save(
            ticket,
            &matches_path(),
            &self.overrides,
            "the local matches",
        )
    }

    #[cfg(test)]
    pub fn save_to(&self, path: &Path) -> bool {
        super::save_json(path, &self.overrides, "the local matches")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(id: &str) -> ManualMatch {
        ManualMatch {
            video_id: id.into(),
            title: "Song".into(),
            artist: "Band".into(),
        }
    }

    #[test]
    fn round_trips_manual_matches_and_unmatched_overrides() {
        let dir = std::env::temp_dir().join(format!("lily-local-matches-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("local_matches.json");

        let mut store = LocalMatches::default();
        assert!(store.is_empty());
        assert!(!store.set_match(r"C:\M\bad.flac", sample("../evil")));
        assert!(store.set_match(r"C:\M\a.flac", sample("dQw4w9WgXcQ")));
        assert!(store.has_video_id("dQw4w9WgXcQ"));
        assert!(!store.has_video_id("abcdefghijk"));
        assert!(!store.set_match(r"C:\M\a.flac", sample("dQw4w9WgXcQ")));
        assert!(store.set_unmatched(r"C:\M\b.m4a"));
        assert!(store.is_unmatched(r"C:\M\b.m4a"));

        let (copy, rev) = store.unsaved().unwrap();
        assert!(copy.save_to(&path));
        store.saved_up_to(rev);
        assert!(store.unsaved().is_none());

        let loaded = LocalMatches::load_from(&path);
        assert_eq!(
            loaded.get(r"C:\M\a.flac"),
            Some(&MatchOverride::Matched(sample("dQw4w9WgXcQ")))
        );
        assert_eq!(loaded.get(r"C:\M\b.m4a"), Some(&MatchOverride::Unmatched));
        assert!(store.clear(r"C:\M\b.m4a"));
        assert!(!store.clear(r"C:\M\b.m4a"));
        assert_eq!(store.get(r"C:\M\b.m4a"), None);

        // A corrupt entry or bad video ID is skipped without losing valid ones.
        std::fs::write(
            &path,
            r#"{"C:\\M\\ok.flac":{"kind":"matched","video_id":"dQw4w9WgXcQ","title":"T","artist":"A"},"C:\\M\\bad.flac":{"kind":"matched","video_id":"not-id","title":"T","artist":"A"},"C:\\M\\junk.flac":42}"#,
        )
        .unwrap();
        let partial = LocalMatches::load_from(&path);
        assert_eq!(partial.overrides.len(), 1);
        assert!(partial.get(r"C:\M\ok.flac").is_some());

        // Windows path casing, forward slashes, trailing slashes and verbatim prefixes match.
        assert_eq!(
            partial.get("c:/m/OK.FLAC"),
            Some(&MatchOverride::Matched(ManualMatch {
                video_id: "dQw4w9WgXcQ".into(),
                title: "T".into(),
                artist: "A".into(),
            }))
        );
        assert!(partial.get(r"\\?\C:\M\ok.flac").is_some());
        let mut unc = LocalMatches::default();
        assert!(unc.set_unmatched(r"\\?\UNC\Server\Share\Track.flac"));
        assert!(unc.is_unmatched("//server/share/track.flac/"));
        assert!(!unc.set_unmatched(r"\\SERVER\share\track.flac"));
        assert!(unc.clear(r"\\server\SHARE\track.flac"));
        assert!(!unc.is_unmatched(r"\\?\UNC\Server\Share\Track.flac"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
