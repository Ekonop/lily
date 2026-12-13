//! On-device playlists and saved albums for when nobody's signed in.

use std::{collections::HashSet, path::PathBuf};

use serde::{Deserialize, Serialize};

use super::{
    LOCAL_LIBRARY_SAVES, data_dir, deserialize_each_vec, deserialize_object,
    files::{SaveHold, Store},
    new_id, trimmed_name,
};
use crate::api::{Card, CardKind, PlaylistOption, Track};

/// Far past any realistic local library file.
pub(super) const MOST_BYTES: u64 = 16 << 20;

static KEEP_FILE: SaveHold = SaveHold::new();

/// One local playlist kept on this PC, with each song stored once.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LocalPlaylist {
    pub id: String,
    pub title: String,
    pub tracks: Vec<Track>,
}

impl<'de> Deserialize<'de> for LocalPlaylist {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            id: String,
            title: String,
            #[serde(default, deserialize_with = "deserialize_each_vec")]
            tracks: Vec<Track>,
        }
        let raw = Raw::deserialize(deserializer)?;
        let id = raw.id.trim().to_owned();
        if id.is_empty() {
            return Err(serde::de::Error::custom("empty playlist id"));
        }
        let title = trimmed_name(&raw.title)
            .ok_or_else(|| serde::de::Error::custom("empty playlist title"))?;
        let mut held = HashSet::new();
        let tracks = raw
            .tracks
            .into_iter()
            .filter(|t| held.insert(t.id.clone()))
            .collect();
        Ok(Self { id, title, tracks })
    }
}

/// Local playlists and saved cards, newest first.
#[derive(Debug, Default, Clone, PartialEq, Serialize)]
pub struct LocalLibrary {
    playlists: Vec<LocalPlaylist>,
    saved: Vec<Card>,
}

impl<'de> Deserialize<'de> for LocalLibrary {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Raw {
            #[serde(deserialize_with = "deserialize_each_vec")]
            playlists: Vec<LocalPlaylist>,
            #[serde(deserialize_with = "deserialize_each_vec")]
            saved: Vec<Card>,
        }
        let raw: Raw = deserialize_object(deserializer)?;
        let mut seen_playlists = HashSet::new();
        let playlists = raw
            .playlists
            .into_iter()
            .filter(|p| seen_playlists.insert(p.id.clone()))
            .collect();
        let mut seen_saved = HashSet::new();
        let saved = raw
            .saved
            .into_iter()
            .filter(|c| seen_saved.insert((c.kind.as_str(), c.id.clone())))
            .collect();
        Ok(Self { playlists, saved })
    }
}

fn path() -> PathBuf {
    data_dir().join("locals.json")
}

fn store() -> Store<'static> {
    Store::new(
        &KEEP_FILE,
        &LOCAL_LIBRARY_SAVES,
        MOST_BYTES,
        "locals.json",
        "the local library",
    )
}

impl LocalLibrary {
    /// Reads `locals.json`, setting aside a corrupt file rather than overwriting it later.
    pub fn load() -> Self {
        store().load(&path())
    }

    /// Whether the file found at load wouldn't read, so this holds none of it.
    pub fn is_held() -> bool {
        KEEP_FILE.is_held()
    }

    /// Saves atomically in ticket order; returns whether the write succeeded.
    pub fn save(&self, ticket: u64) -> bool {
        store().save(ticket, &path(), self)
    }

    /// `save` for a backup the user chose to restore, which may replace a
    /// file the load couldn't read.
    pub fn save_restored(&self, ticket: u64) -> bool {
        store().save_restored(ticket, &path(), self)
    }

    pub fn playlists(&self) -> &[LocalPlaylist] {
        &self.playlists
    }

    pub fn saved(&self) -> &[Card] {
        &self.saved
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.playlists.is_empty() && self.saved.is_empty()
    }

    pub fn playlist(&self, id: &str) -> Option<&LocalPlaylist> {
        self.playlists.iter().find(|p| p.id == id)
    }

    /// Lists playlists for the picker, marking any that already hold every ID in `adding`.
    pub fn options<S: AsRef<str>>(&self, adding: &[S]) -> Vec<PlaylistOption> {
        self.playlists
            .iter()
            .map(|playlist| {
                let held: HashSet<&str> = playlist.tracks.iter().map(|t| t.id.as_str()).collect();
                PlaylistOption {
                    id: playlist.id.clone(),
                    title: playlist.title.clone(),
                    contains: adding.iter().all(|id| held.contains(id.as_ref())),
                }
            })
            .collect()
    }

    /// Makes a new playlist at the top, deduplicating `tracks`; `None` for an empty title.
    pub fn create(&mut self, title: &str, tracks: Vec<Track>) -> Option<String> {
        let title = trimmed_name(title)?;
        let id = new_id();
        self.playlists.insert(
            0,
            LocalPlaylist {
                id: id.clone(),
                title,
                tracks: Vec::new(),
            },
        );
        self.add(&id, tracks);
        Some(id)
    }

    /// Appends tracks not already in playlist `id`, returning whether any were added.
    pub fn add(&mut self, id: &str, tracks: Vec<Track>) -> bool {
        let Some(playlist) = self.playlists.iter_mut().find(|p| p.id == id) else {
            return false;
        };
        let mut held: HashSet<String> = playlist.tracks.iter().map(|t| t.id.clone()).collect();
        let before = playlist.tracks.len();
        for track in tracks {
            if held.insert(track.id.clone()) {
                playlist.tracks.push(track);
            }
        }
        playlist.tracks.len() != before
    }

    /// Removes tracks whose IDs appear in `track_ids`, returning whether any were removed.
    pub fn remove<S: AsRef<str>>(&mut self, id: &str, track_ids: &[S]) -> bool {
        let Some(playlist) = self.playlists.iter_mut().find(|p| p.id == id) else {
            return false;
        };
        let gone: HashSet<&str> = track_ids.iter().map(AsRef::as_ref).collect();
        let before = playlist.tracks.len();
        playlist.tracks.retain(|t| !gone.contains(t.id.as_str()));
        playlist.tracks.len() != before
    }

    /// Renames playlist `id`, ignoring an empty title; returns whether it changed.
    pub fn rename(&mut self, id: &str, title: &str) -> bool {
        let Some(title) = trimmed_name(title) else {
            return false;
        };
        let Some(playlist) = self.playlists.iter_mut().find(|p| p.id == id) else {
            return false;
        };
        if playlist.title == title {
            return false;
        }
        playlist.title = title;
        true
    }

    /// Deletes playlist `id`, returning whether it existed.
    pub fn delete(&mut self, id: &str) -> bool {
        let before = self.playlists.len();
        self.playlists.retain(|p| p.id != id);
        self.playlists.len() != before
    }

    pub fn is_saved(&self, kind: CardKind, id: &str) -> bool {
        self.saved.iter().any(|c| c.kind == kind && c.id == id)
    }

    /// Saves `card` at the top or removes it if already saved; returns whether it's now saved.
    pub fn toggle_saved(&mut self, card: Card) -> bool {
        if self.is_saved(card.kind, &card.id) {
            self.saved
                .retain(|c| c.kind != card.kind || c.id != card.id);
            false
        } else {
            self.saved.insert(0, card);
            true
        }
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
    fn holds_each_song_once_and_supports_full_crud() {
        let mut lib = LocalLibrary::default();
        assert!(lib.create("   ", vec![song("a")]).is_none());
        let id = lib
            .create(" Mix ", vec![song("a"), song("b"), song("c"), song("a")])
            .unwrap();
        assert_eq!(lib.playlist(&id).unwrap().title, "Mix");
        assert!(lib.add(&id, vec![song("c"), song("d")]));
        assert!(!lib.add(&id, vec![song("a")]), "already held");
        let ids: Vec<&str> = lib
            .playlist(&id)
            .unwrap()
            .tracks
            .iter()
            .map(|t| t.id.as_str())
            .collect();
        assert_eq!(ids, ["a", "b", "c", "d"]);

        assert!(lib.options(&["a", "d"])[0].contains);
        assert!(!lib.options(&["a", "e"])[0].contains);

        assert!(lib.remove(&id, &["a", "c"]));
        let ids: Vec<&str> = lib
            .playlist(&id)
            .unwrap()
            .tracks
            .iter()
            .map(|t| t.id.as_str())
            .collect();
        assert_eq!(ids, ["b", "d"]);

        assert!(!lib.rename(&id, "  "));
        assert!(lib.rename(&id, " Late Night "));
        assert_eq!(lib.playlist(&id).unwrap().title, "Late Night");

        let second = lib.create("Second", vec![]).unwrap();
        assert_eq!(lib.playlists()[0].id, second, "newest first");
        assert!(lib.delete(&id));
        assert!(lib.playlist(&id).is_none());
        assert!(!lib.delete(&id));
    }

    #[test]
    fn saving_twice_removes_card() {
        let mut lib = LocalLibrary::default();
        let album = Card::bare(CardKind::Album, "MPREb_x", "X");
        assert!(lib.toggle_saved(album.clone()));
        assert!(lib.is_saved(CardKind::Album, "MPREb_x"));
        assert!(!lib.is_saved(CardKind::Playlist, "MPREb_x"));
        assert!(!lib.toggle_saved(album));
        assert!(lib.saved().is_empty());
    }

    #[test]
    fn corrupt_entries_drop_only_themselves() {
        let json = r#"{
            "playlists": [
                {"id": "p1", "title": "Mix", "tracks": [{"id": "a", "title": "A"}, {"title": 1}]},
                {"title": "missing id"},
                {"id": "p2", "title": "  ", "tracks": []}
            ],
            "saved": [
                {"kind": "Album", "id": "MPREb_x", "title": "X"},
                {"kind": "Planet", "id": "bad"}
            ]
        }"#;
        let lib: LocalLibrary = serde_json::from_str(json).unwrap();
        assert_eq!(lib.playlists().len(), 1);
        assert_eq!(lib.playlists()[0].id, "p1");
        assert_eq!(lib.playlists()[0].tracks.len(), 1);
        assert_eq!(lib.playlists()[0].tracks[0].id, "a");
        assert_eq!(lib.saved().len(), 1);
        assert_eq!(lib.saved()[0].id, "MPREb_x");

        let empty: LocalLibrary = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, LocalLibrary::default());
    }

    #[test]
    fn unreadable_file_is_set_aside_instead_of_lost() {
        let dir = std::env::temp_dir().join(format!("lily-locals-aside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("locals.json");
        std::fs::write(&file, "{broken").unwrap();
        let hold = SaveHold::new();
        let saves = crate::settings::Saves::new();
        let test_store = Store::new(
            &hold,
            &saves,
            MOST_BYTES,
            "locals.json",
            "the local library",
        );
        let lib: LocalLibrary = test_store.load(&file);
        assert!(lib.is_empty());
        assert!(!hold.is_held());
        assert!(!file.exists());
        let set_aside = std::fs::read_dir(&dir).unwrap().flatten().any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("locals.unreadable-")
        });
        assert!(set_aside);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hold_blocks_saves_until_save_restored_and_rejects_non_objects() {
        assert!(serde_json::from_str::<LocalLibrary>(r#""nope""#).is_err());
        assert!(serde_json::from_str::<LocalLibrary>("[]").is_err());
        assert!(serde_json::from_str::<LocalLibrary>("123").is_err());
        assert!(serde_json::from_str::<LocalLibrary>(r#"{"playlists":"nope"}"#).is_err());

        let dir = std::env::temp_dir().join(format!("lily-locals-hold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("locals.json");
        std::fs::create_dir_all(&file).unwrap();
        let hold = SaveHold::new();
        let saves = crate::settings::Saves::new();
        let test_store = Store::new(
            &hold,
            &saves,
            MOST_BYTES,
            "locals.json",
            "the local library",
        );

        let loaded: LocalLibrary = test_store.load(&file);
        assert!(loaded.is_empty());
        assert!(hold.is_held());

        // swap in a real file to simulate an initially locked file unlocking later
        std::fs::remove_dir(&file).unwrap();
        let mut on_disk = LocalLibrary::default();
        on_disk.create("Original", vec![song("orig")]);
        std::fs::write(&file, serde_json::to_vec(&on_disk).unwrap()).unwrap();

        assert!(!test_store.save(saves.ticket(), &file, &LocalLibrary::default()));
        assert!(hold.is_held());
        assert_eq!(
            crate::settings::read_json::<LocalLibrary>(&file).as_ref(),
            Some(&on_disk)
        );

        let mut restored = LocalLibrary::default();
        restored.create("Restored", vec![song("new")]);
        assert!(test_store.save_restored(saves.ticket(), &file, &restored));
        assert!(!hold.is_held());
        assert_eq!(
            crate::settings::read_json::<LocalLibrary>(&file).as_ref(),
            Some(&restored)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
