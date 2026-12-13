//! Each song's lyrics source and timing, as set by hand in the lyrics panel.

use std::{
    collections::{HashSet, VecDeque},
    path::PathBuf,
};

use serde::{Deserialize, Serialize};

use super::{
    LYRICS_PICKS_SAVES, data_dir,
    files::{SaveHold, Store},
};
use crate::api::lyrics::Source;

/// Five seconds either way, in tenths.
pub const MAX_TENTHS: i8 = 50;
const PICKS_LIMIT: usize = 300;
pub(super) const MOST_BYTES: u64 = 1 << 20;

static KEEP_FILE: SaveHold = SaveHold::new();

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pick {
    /// `None` takes the lyrics chosen as they are found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
    /// Tenths of a second the lines move later, earlier below zero, so steps
    /// add up exactly.
    #[serde(default)]
    pub tenths: i8,
    /// Sources reported wrong for the song, skipped by Automatic.
    #[serde(default, skip_serializing_if = "HashSet::is_empty")]
    pub wrong: HashSet<Source>,
    /// The search result picked by hand at `source`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<String>,
}

impl Pick {
    pub fn is_default(&self) -> bool {
        self.source.is_none() && self.tenths == 0 && self.wrong.is_empty() && self.record.is_none()
    }

    pub fn seconds(&self) -> f64 {
        f64::from(self.tenths) / 10.0
    }

    pub fn record_key(&self) -> Option<(Source, &str)> {
        self.source.zip(self.record.as_deref())
    }

    /// Whether lyrics cached for `record` are the ones this pick wants.
    pub fn matches_record(&self, record: Option<&(Source, String)>) -> bool {
        self.record_key() == record.map(|(source, id)| (*source, id.as_str()))
    }

    /// As it applies to lyrics from `shown`: timing set for a source that
    /// wasn't found doesn't fit those shown instead.
    pub fn applied_to(&self, shown: impl Into<Option<Source>>) -> Self {
        let shown = shown.into();
        if self.source.is_some_and(|source| Some(source) != shown) {
            Self {
                tenths: 0,
                ..self.clone()
            }
        } else {
            self.clone()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    id: String,
    #[serde(flatten)]
    pick: Pick,
}

/// The songs' picks, the most recently set first. Kept in memory until
/// `save`, as History is.
#[derive(Debug, Default, Clone)]
pub struct LyricsPicks {
    songs: VecDeque<Entry>,
    revision: u64,
    saved: u64,
}

/// Compares the picks alone, not how far they were saved.
impl PartialEq for LyricsPicks {
    fn eq(&self, other: &Self) -> bool {
        self.songs == other.songs
    }
}

impl Eq for LyricsPicks {}

/// Serialises as the plain array the file has always held.
impl Serialize for LyricsPicks {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.songs.serialize(serializer)
    }
}

fn picks_path() -> PathBuf {
    data_dir().join("lyrics-picks.json")
}

fn store() -> Store<'static> {
    Store::new(
        &KEEP_FILE,
        &LYRICS_PICKS_SAVES,
        MOST_BYTES,
        "lyrics-picks.json",
        "the lyrics picks",
    )
}

impl<'de> Deserialize<'de> for LyricsPicks {
    // Streams picks one raw element at a time so bad entries drop alone.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let entries = super::deserialize_each_vec::<Entry, _>(deserializer)?;
        Ok(Self::from_entries(entries))
    }
}

impl LyricsPicks {
    /// Each entry read on its own and set again oldest first, so a hand edit
    /// brings in no repeats, offsets out of range or more than the limit.
    pub fn load() -> Self {
        store().load(&picks_path())
    }

    /// Whether the file on disk couldn't be read, so backups leave it out.
    pub fn is_held() -> bool {
        KEEP_FILE.is_held()
    }

    fn from_entries(entries: Vec<Entry>) -> Self {
        let mut picks = Self::default();
        for Entry { id, mut pick } in entries.into_iter().rev() {
            pick.tenths = pick.tenths.clamp(-MAX_TENTHS, MAX_TENTHS);
            // drop hand-edited or unsupported search record ids on load
            if pick.record.as_deref().is_some_and(|r| {
                !pick
                    .source
                    .is_some_and(|s| crate::api::lyrics::search::is_valid_record(s, r))
            }) {
                pick.record = None;
            }
            picks.set(&id, pick);
        }
        picks.saved = picks.revision;
        picks
    }

    pub fn get(&self, id: &str) -> Pick {
        (self.songs.iter())
            .find(|e| e.id == id)
            .map(|e| e.pick.clone())
            .unwrap_or_default()
    }

    /// Puts `id` first, its tenths already within `MAX_TENTHS`; picking a
    /// source clears it from `wrong`, and a default pick is dropped.
    pub fn set(&mut self, id: &str, mut pick: Pick) -> bool {
        if let Some(source) = pick.source {
            pick.wrong.remove(&source);
        }
        let at = self.songs.iter().position(|e| e.id == id);
        let unchanged = match at {
            Some(at) => at == 0 && self.songs[0].pick == pick,
            None => pick.is_default(),
        };
        if unchanged {
            return false;
        }
        if let Some(at) = at {
            self.songs.remove(at);
        }
        if !pick.is_default() {
            self.songs.push_front(Entry {
                id: id.to_owned(),
                pick,
            });
            self.songs.truncate(PICKS_LIMIT);
        }
        self.revision += 1;
        true
    }

    /// Marks `source` wrong for `id`, dropping any chosen source, record and timing.
    pub fn report_wrong(&mut self, id: &str, source: Source) -> bool {
        let mut wrong = self.get(id).wrong;
        wrong.insert(source);
        self.set(
            id,
            Pick {
                source: None,
                tenths: 0,
                wrong,
                record: None,
            },
        )
    }

    /// A copy to save and the revision it holds, if not yet known to be saved.
    pub fn unsaved(&self) -> Option<(Self, u64)> {
        (self.revision != self.saved).then(|| {
            let copy = Self {
                songs: self.songs.clone(),
                ..Self::default()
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
        store().save(ticket, &picks_path(), self)
    }

    /// Saves a restored backup, lifting any hold from an unreadable file.
    pub fn save_restored(&self, ticket: u64) -> bool {
        store().save_restored(ticket, &picks_path(), self)
    }

    /// Counts on from `previous`, unsaved until a save writes this copy, so a
    /// save of `previous` still in flight can't mark it or later edits saved.
    pub fn continue_from(&mut self, previous: &Self) {
        self.saved = previous.revision.max(previous.saved);
        self.revision = self.saved + 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pick(source: Option<Source>, tenths: i8) -> Pick {
        Pick {
            source,
            tenths,
            wrong: HashSet::new(),
            record: None,
        }
    }

    #[test]
    fn keeps_the_latest_picks_set_within_range() {
        let mut picks = LyricsPicks::default();
        assert!(picks.set("a", pick(Some(Source::KuGou), 3)));
        assert!(picks.set("b", pick(None, -5)));
        assert!(!picks.set("b", pick(None, -5)), "the same again");
        assert!(picks.set("a", pick(Some(Source::KuGou), 3)), "moved first");
        assert_eq!(picks.get("b"), pick(None, -5));
        assert_eq!(picks.get("c"), Pick::default());
        assert!(!picks.set("c", Pick::default()));
        picks.set("a", Pick::default());
        assert_eq!(picks.songs.len(), 1, "as found and on time is dropped");
        for i in 0..PICKS_LIMIT {
            picks.set(&i.to_string(), pick(None, 1));
        }
        assert_eq!(picks.songs.len(), PICKS_LIMIT);
        assert_eq!(picks.get("b"), Pick::default(), "the oldest went");

        let read = |json: &str| serde_json::from_str::<LyricsPicks>(json).unwrap();
        let saved = serde_json::to_string(&picks.songs).unwrap();
        assert_eq!(read(&saved).songs.len(), PICKS_LIMIT);
        let edited = read(
            r#"[{"id":"x","tenths":2},{"id":"y","source":"lrcred"},{"id":"x","tenths":9},{"id":"z","source":"newsite"},{"id":"w","tenths":-80}]"#,
        );
        assert_eq!(edited.get("x"), pick(None, 2), "the newer of a repeat");
        assert_eq!(edited.get("w"), pick(None, -MAX_TENTHS), "clamped");
        assert_eq!(edited.get("y"), pick(Some(Source::LrcRed), 0));
        assert_eq!(edited.get("z"), Pick::default(), "one that won't read");
        assert!(edited.unsaved().is_none(), "as saved");
        let (_, revision) = picks.unsaved().unwrap();
        picks.saved_up_to(revision);
        picks.set("b", Pick::default());
        assert!(picks.unsaved().is_none(), "nothing changed");
    }

    #[test]
    fn a_late_save_of_the_old_picks_never_marks_restored_edits_saved() {
        let mut old = LyricsPicks::default();
        old.set("a", pick(None, 1));
        old.set("b", pick(None, 2));
        let (_, in_flight) = old.unsaved().unwrap();
        let mut restored: LyricsPicks = serde_json::from_str(r#"[{"id":"c","tenths":3}]"#).unwrap();
        restored.continue_from(&old);
        restored.saved_up_to(in_flight);
        assert!(
            restored.unsaved().is_some(),
            "the restored copy is saved again"
        );
        let (_, written) = restored.unsaved().unwrap();
        restored.saved_up_to(written);
        assert!(restored.unsaved().is_none());
        restored.set("d", pick(None, 4));
        restored.saved_up_to(in_flight);
        assert!(restored.unsaved().is_some());
    }

    #[test]
    fn timing_applies_only_to_the_source_it_was_set_for() {
        let kugou = pick(Some(Source::KuGou), 3);
        assert_eq!(kugou.applied_to(Source::KuGou), kugou);
        assert_eq!(kugou.applied_to(Source::YouTube).tenths, 0, "not found");
        assert_eq!(kugou.applied_to(None).tenths, 0, "local file's own");
        assert_eq!(pick(None, 3).applied_to(Source::LrcRed).tenths, 3);
        assert_eq!(pick(None, 3).applied_to(None).tenths, 3);
    }

    #[test]
    fn wrong_reports_persist_and_clear_when_source_is_picked() {
        let mut picks = LyricsPicks::default();
        assert!(picks.report_wrong("a", Source::YouTube));
        assert!(!picks.get("a").is_default());
        assert_eq!(picks.get("a").wrong, HashSet::from([Source::YouTube]));
        assert!(picks.report_wrong("a", Source::KuGou));
        assert_eq!(
            picks.get("a").wrong,
            HashSet::from([Source::YouTube, Source::KuGou])
        );

        let json = serde_json::to_string(&picks.songs).unwrap();
        let reloaded: LyricsPicks = serde_json::from_str(&json).unwrap();
        assert_eq!(reloaded.get("a"), picks.get("a"));

        // Picking YouTube by hand takes its wrong report back while keeping KuGou's.
        let mut manual = picks.get("a");
        manual.source = Some(Source::YouTube);
        assert!(picks.set("a", manual));
        assert_eq!(picks.get("a").source, Some(Source::YouTube));
        assert_eq!(picks.get("a").wrong, HashSet::from([Source::KuGou]));

        // Old JSON without `wrong` still loads cleanly.
        let old = r#"[{"id":"old","source":"kugou","tenths":3}]"#;
        let loaded: LyricsPicks = serde_json::from_str(old).unwrap();
        assert_eq!(loaded.get("old"), pick(Some(Source::KuGou), 3));
    }

    #[test]
    fn searched_record_round_trips_and_legacy_json_loads_cleanly() {
        // legacy entries without `record` still load with `record: None`
        let legacy: LyricsPicks =
            serde_json::from_str(r#"[{"id":"old","source":"lrclib","tenths":2}]"#).unwrap();
        let old = legacy.get("old");
        assert_eq!(old, pick(Some(Source::Lrclib), 2));
        assert!(old.record.is_none());
        assert_eq!(old.record_key(), None);
        let legacy_json = serde_json::to_string(&legacy.songs).unwrap();
        assert!(!legacy_json.contains("record"));

        let mut picks = LyricsPicks::default();
        let lrclib = Pick {
            source: Some(Source::Lrclib),
            tenths: 3,
            wrong: HashSet::new(),
            record: Some("42".to_owned()),
        };
        let netease = Pick {
            source: Some(Source::NetEase),
            tenths: 0,
            wrong: HashSet::new(),
            record: Some("987654321".to_owned()),
        };
        assert!(!lrclib.is_default());
        assert_eq!(lrclib.record_key(), Some((Source::Lrclib, "42")));
        assert_eq!(netease.record_key(), Some((Source::NetEase, "987654321")));
        assert!(picks.set("a", lrclib.clone()));
        assert!(!picks.set("a", lrclib.clone()));
        assert!(picks.set("b", netease.clone()));

        let json = serde_json::to_string(&picks.songs).unwrap();
        assert!(json.contains(r#""record":"42""#));
        assert!(json.contains(r#""record":"987654321""#));
        let reloaded: LyricsPicks = serde_json::from_str(&json).unwrap();
        assert_eq!(reloaded.get("a"), lrclib);
        assert_eq!(reloaded.get("b"), netease);
        assert!(reloaded.unsaved().is_none());

        // a bare record without a source isn't default, but has no record key
        let orphan = Pick {
            record: Some("42".to_owned()),
            ..Pick::default()
        };
        assert!(!orphan.is_default());
        assert_eq!(orphan.record_key(), None);
    }

    #[test]
    fn invalid_or_unsupported_records_are_cleared_on_load() {
        let edited: LyricsPicks = serde_json::from_str(
            r#"[
                {"id":"ok_lrc","source":"lrclib","record":"42"},
                {"id":"ok_ne","source":"netease","record":"123456","tenths":-4},
                {"id":"traversal","source":"lrclib","record":"../1"},
                {"id":"query","source":"netease","record":"42&x=1"},
                {"id":"space","source":"lrclib","record":" 42"},
                {"id":"unicode","source":"netease","record":"٤٢"},
                {"id":"empty","source":"lrclib","record":""},
                {"id":"youtube","source":"youtube","record":"42"},
                {"id":"kugou","source":"kugou","record":"42"},
                {"id":"captions","source":"captions","record":"42"},
                {"id":"orphan","record":"42"}
            ]"#,
        )
        .unwrap();

        assert_eq!(
            edited.get("ok_lrc"),
            Pick {
                source: Some(Source::Lrclib),
                record: Some("42".to_owned()),
                ..Pick::default()
            }
        );
        assert_eq!(
            edited.get("ok_ne"),
            Pick {
                source: Some(Source::NetEase),
                tenths: -4,
                record: Some("123456".to_owned()),
                ..Pick::default()
            }
        );
        assert_eq!(edited.get("traversal"), pick(Some(Source::Lrclib), 0));
        assert_eq!(edited.get("query"), pick(Some(Source::NetEase), 0));
        assert_eq!(edited.get("space"), pick(Some(Source::Lrclib), 0));
        assert_eq!(edited.get("unicode"), pick(Some(Source::NetEase), 0));
        assert_eq!(edited.get("empty"), pick(Some(Source::Lrclib), 0));
        assert_eq!(edited.get("youtube"), pick(Some(Source::YouTube), 0));
        assert_eq!(edited.get("kugou"), pick(Some(Source::KuGou), 0));
        assert_eq!(edited.get("captions"), pick(Some(Source::Captions), 0));
        assert_eq!(edited.get("orphan"), Pick::default());
        assert!(!edited.songs.iter().any(|e| e.id == "orphan"));
        assert!(edited.unsaved().is_none());
    }

    #[test]
    fn report_wrong_clears_picked_record() {
        let mut picks = LyricsPicks::default();
        assert!(picks.set(
            "a",
            Pick {
                source: Some(Source::Lrclib),
                tenths: 4,
                wrong: HashSet::from([Source::KuGou]),
                record: Some("42".to_owned()),
            },
        ));
        assert_eq!(picks.get("a").record_key(), Some((Source::Lrclib, "42")));

        assert!(picks.report_wrong("a", Source::Lrclib));
        let after = picks.get("a");
        assert_eq!(after.source, None);
        assert_eq!(after.tenths, 0);
        assert_eq!(after.record, None);
        assert_eq!(after.record_key(), None);
        assert_eq!(after.wrong, HashSet::from([Source::KuGou, Source::Lrclib]));

        // re-picking a searched record clears its source from wrong again
        assert!(picks.set(
            "a",
            Pick {
                source: Some(Source::Lrclib),
                tenths: 0,
                wrong: after.wrong,
                record: Some("99".to_owned()),
            },
        ));
        assert_eq!(picks.get("a").record_key(), Some((Source::Lrclib, "99")));
        assert_eq!(picks.get("a").wrong, HashSet::from([Source::KuGou]));
    }

    #[test]
    fn serializes_picks_preserving_record_and_netease_and_captions_sources_and_rejects_bad_payloads()
     {
        let mut picks = LyricsPicks::default();
        let netease = Pick {
            source: Some(Source::NetEase),
            tenths: -4,
            wrong: HashSet::from([Source::YouTube]),
            record: Some("987654321".to_owned()),
        };
        let captions = Pick {
            source: Some(Source::Captions),
            tenths: 3,
            wrong: HashSet::from([Source::NetEase]),
            record: None,
        };
        let lrclib = Pick {
            source: Some(Source::Lrclib),
            tenths: 1,
            wrong: HashSet::new(),
            record: Some("42".to_owned()),
        };
        assert!(picks.set("song_ne", netease.clone()));
        assert!(picks.set("song_cap", captions.clone()));
        assert!(picks.set("song_lrc", lrclib.clone()));
        assert!(picks.unsaved().is_some());

        // serialise LyricsPicks itself, as backups do
        let json = serde_json::to_string(&picks).unwrap();
        assert!(json.contains(r#""source":"netease""#));
        assert!(json.contains(r#""source":"captions""#));
        assert!(json.contains(r#""record":"987654321""#));
        assert!(json.contains(r#""record":"42""#));

        let reloaded: LyricsPicks = serde_json::from_str(&json).unwrap();
        assert!(reloaded.unsaved().is_none());
        assert_eq!(reloaded, picks, "PartialEq ignores revision and saved");
        assert_eq!(picks.clone(), picks);
        assert_eq!(reloaded.get("song_ne"), netease);
        assert_eq!(reloaded.get("song_cap"), captions);
        assert_eq!(reloaded.get("song_lrc"), lrclib);

        assert!(serde_json::from_str::<LyricsPicks>(r#""nope""#).is_err());
        assert!(serde_json::from_str::<LyricsPicks>("{}").is_err());
        assert!(serde_json::from_str::<LyricsPicks>("123").is_err());
        assert!(serde_json::from_str::<LyricsPicks>("null").is_err());
    }

    #[test]
    fn hold_blocks_saves_until_save_restored_lifts_it() {
        let dir = std::env::temp_dir().join(format!("lily-lyrics-hold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("lyrics-picks.json");
        std::fs::create_dir_all(&file).unwrap();
        let hold = SaveHold::new();
        let saves = crate::settings::Saves::new();
        let test_store = Store::new(
            &hold,
            &saves,
            MOST_BYTES,
            "lyrics-picks.json",
            "the lyrics picks",
        );

        let loaded: LyricsPicks = test_store.load(&file);
        assert_eq!(loaded, LyricsPicks::default());
        assert!(hold.is_held());

        // swap in an existing file to verify normal saves never clobber an unloaded file
        std::fs::remove_dir(&file).unwrap();
        let mut on_disk = LyricsPicks::default();
        on_disk.set("orig", pick(Some(Source::Captions), 2));
        std::fs::write(&file, serde_json::to_vec(&on_disk).unwrap()).unwrap();

        assert!(!test_store.save(saves.ticket(), &file, &LyricsPicks::default()));
        assert!(hold.is_held());
        assert_eq!(
            crate::settings::read_json::<LyricsPicks>(&file).as_ref(),
            Some(&on_disk)
        );

        let mut restored = LyricsPicks::default();
        restored.set(
            "ne",
            Pick {
                source: Some(Source::NetEase),
                tenths: -2,
                wrong: HashSet::new(),
                record: Some("777".to_owned()),
            },
        );
        assert!(test_store.save_restored(saves.ticket(), &file, &restored));
        assert!(!hold.is_held());
        assert_eq!(
            crate::settings::read_json::<LyricsPicks>(&file).as_ref(),
            Some(&restored)
        );

        // corrupt file is moved aside instead of holding future saves
        std::fs::write(&file, "{broken").unwrap();
        let after_corrupt: LyricsPicks = test_store.load(&file);
        assert_eq!(after_corrupt, LyricsPicks::default());
        assert!(!hold.is_held());
        assert!(!file.exists());
        let set_aside = std::fs::read_dir(&dir).unwrap().flatten().any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("lyrics-picks.unreadable-")
        });
        assert!(set_aside);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
