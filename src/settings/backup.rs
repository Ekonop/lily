//! A settings backup: the settings that make sense on another PC, and any
//! stores the user ticked, each checked whole before anything is replaced.

use std::{
    io::{self, BufWriter, Write},
    path::Path,
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::value::RawValue;

use super::{
    Episodes, Fields, LocalLibrary, LyricsPicks, ReadJsonError, Replay, SETTINGS_MAX, Settings,
    Versions, episodes, local_library, lyrics_picks, replay, try_read_json_within, versions,
    write_atomic_parts,
};
use crate::i18n::tr;

const BACKUP_APP: &str = "Lily";
const BACKUP_VERSION: u32 = 1;
const BACKUP_MAX: u64 = 50_000_000;

/// Names Lily, as any JSON object would read as settings.
#[derive(Serialize, Deserialize)]
struct Backup<S, D> {
    app: String,
    version: u32,
    settings: S,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    data: Option<D>,
}

/// A store a backup can carry beside the settings, in the menu's order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupSection {
    Locals,
    Replay,
    Lyrics,
    Versions,
    Episodes,
}

impl BackupSection {
    pub const ALL: [Self; 5] = [
        Self::Locals,
        Self::Replay,
        Self::Lyrics,
        Self::Versions,
        Self::Episodes,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::Locals => tr!("Playlists on this PC"),
            Self::Replay => tr!("Replay stats"),
            Self::Lyrics => tr!("Lyrics picked by hand"),
            Self::Versions => tr!("Versions picked by hand"),
            Self::Episodes => tr!("Where episodes were left"),
        }
    }
}

/// The stores a backup carries under `data`.
#[derive(Debug, Default, Serialize)]
pub struct BackupData {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locals: Option<LocalLibrary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replay: Option<Replay>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lyrics: Option<LyricsPicks>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub versions: Option<Versions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episodes: Option<Episodes>,
}

/// `BackupData` as read, each section left raw until its size is checked.
#[derive(Deserialize)]
struct RawData<'a> {
    #[serde(borrow, default)]
    locals: Option<&'a RawValue>,
    #[serde(borrow, default)]
    replay: Option<&'a RawValue>,
    #[serde(borrow, default)]
    lyrics: Option<&'a RawValue>,
    #[serde(borrow, default)]
    versions: Option<&'a RawValue>,
    #[serde(borrow, default)]
    episodes: Option<&'a RawValue>,
}

/// One section, refused whole when it's bad or bigger than its own file may
/// be, as the next load would set a bigger file aside.
fn section<T: DeserializeOwned>(
    raw: Option<&RawValue>,
    most_bytes: u64,
) -> Result<Option<T>, &'static str> {
    let Some(raw) = raw else { return Ok(None) };
    if raw.get().len() as u64 > most_bytes {
        return Err(tr!("This file is too large to be a settings backup."));
    }
    serde_json::from_str(raw.get())
        .map(Some)
        .map_err(|_| tr!("This file isn't a Lily settings backup."))
}

impl BackupData {
    fn has(&self, section: BackupSection) -> bool {
        match section {
            BackupSection::Locals => self.locals.is_some(),
            BackupSection::Replay => self.replay.is_some(),
            BackupSection::Lyrics => self.lyrics.is_some(),
            BackupSection::Versions => self.versions.is_some(),
            BackupSection::Episodes => self.episodes.is_some(),
        }
    }

    pub fn sections(&self) -> Vec<BackupSection> {
        BackupSection::ALL
            .into_iter()
            .filter(|&section| self.has(section))
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        !BackupSection::ALL
            .into_iter()
            .any(|section| self.has(section))
    }
}

/// A backup checked whole, held until the user confirms or cancels.
#[derive(Debug)]
pub struct ParsedBackup {
    pub settings: Fields,
    pub data: Option<BackupData>,
}

impl Settings {
    fn backup_envelope<'a>(&self, data: Option<&'a BackupData>) -> Backup<Self, &'a BackupData> {
        Backup {
            app: BACKUP_APP.into(),
            version: BACKUP_VERSION,
            settings: Self::default().restoring(self.clone()),
            data: data.filter(|d| !d.is_empty()),
        }
    }

    /// Streamed straight to disk, compact, as Replay alone can run to many MB.
    pub fn write_backup(&self, path: &Path, data: Option<&BackupData>) -> io::Result<()> {
        let envelope = self.backup_envelope(data);
        write_atomic_parts(path, |file| {
            let mut writer = BufWriter::new(file);
            serde_json::to_writer(&mut writer, &envelope).map_err(io::Error::other)?;
            writer.flush()
        })
    }

    /// A backup file's contents, or why it isn't one.
    pub fn read_backup(path: &Path) -> Result<ParsedBackup, String> {
        let backup: Backup<Fields, Box<RawValue>> = match try_read_json_within(path, BACKUP_MAX) {
            Ok(backup) => backup,
            Err(ReadJsonError::Io(e)) => return Err(tr!("Couldn't read the file: {}", e)),
            Err(ReadJsonError::TooLarge) => {
                return Err(tr!("This file is too large to be a settings backup.").into());
            }
            Err(ReadJsonError::Invalid) => {
                return Err(tr!("This file isn't a Lily settings backup.").into());
            }
        };
        Self::validate_backup(backup).map_err(Into::into)
    }

    #[cfg(test)]
    pub(super) fn backup(&self) -> serde_json::Result<Vec<u8>> {
        serde_json::to_vec(&self.backup_envelope(None))
    }

    #[cfg(test)]
    pub(super) fn from_backup(json: &[u8]) -> Result<ParsedBackup, &'static str> {
        serde_json::from_slice(json)
            .map_err(|_| tr!("This file isn't a Lily settings backup."))
            .and_then(Self::validate_backup)
    }

    fn validate_backup(
        backup: Backup<Fields, Box<RawValue>>,
    ) -> Result<ParsedBackup, &'static str> {
        if backup.app != BACKUP_APP || backup.version == 0 {
            return Err(tr!("This file isn't a Lily settings backup."));
        }
        if backup.version > BACKUP_VERSION {
            return Err(tr!("This backup is from a newer version of Lily."));
        }
        if !Self::recognises_any(&backup.settings) {
            return Err(tr!(
                "This backup has no settings this version of Lily can use."
            ));
        }
        let settings_bytes: usize = (backup.settings.iter())
            .map(|(key, raw)| key.len() + raw.get().len())
            .sum();
        if settings_bytes as u64 > SETTINGS_MAX {
            return Err(tr!("This file is too large to be a settings backup."));
        }
        let data = match backup.data.as_deref() {
            Some(raw) => {
                let raw: RawData = serde_json::from_str(raw.get())
                    .map_err(|_| tr!("This file isn't a Lily settings backup."))?;
                let decoded = BackupData {
                    locals: section(raw.locals, local_library::MOST_BYTES)?,
                    replay: section(raw.replay, replay::MOST_BYTES)?,
                    lyrics: section(raw.lyrics, lyrics_picks::MOST_BYTES)?,
                    versions: section(raw.versions, versions::MOST_BYTES)?,
                    episodes: section(raw.episodes, episodes::MOST_BYTES)?,
                };
                (!decoded.is_empty()).then_some(decoded)
            }
            None => None,
        };
        Ok(ParsedBackup {
            settings: backup.settings,
            data,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::{
        api::{Card, CardKind, Track, lyrics::Source},
        settings::{KeepScreenOn, Look, Pick, StartPage},
    };

    fn track(id: &str, title: &str) -> Track {
        Track {
            id: id.into(),
            title: title.into(),
            ..Default::default()
        }
    }

    #[test]
    fn older_and_null_data_backups_restore_settings_only() {
        let older = Settings::from_backup(
            br#"{"app": "Lily", "version": 1, "settings": {"look": "dark"}}"#,
        )
        .unwrap();
        assert!(older.data.is_none());
        assert_eq!(
            Settings::default().with_backup(older.settings).look,
            Look::Dark
        );

        let with_null = Settings::from_backup(
            br#"{"app": "Lily", "version": 1, "settings": {"look": "light"}, "data": null}"#,
        )
        .unwrap();
        assert!(with_null.data.is_none());
        assert_eq!(
            Settings::default().with_backup(with_null.settings).look,
            Look::Light
        );
    }

    #[test]
    fn a_section_bigger_than_its_own_file_may_be_is_refused() {
        for (key, most_bytes) in [
            ("locals", local_library::MOST_BYTES),
            ("replay", replay::MOST_BYTES),
            ("lyrics", lyrics_picks::MOST_BYTES),
            ("versions", versions::MOST_BYTES),
            ("episodes", episodes::MOST_BYTES),
        ] {
            let pad = "x".repeat(most_bytes as usize);
            let json = format!(
                r#"{{"app": "Lily", "version": 1, "settings": {{"look": "dark"}}, "data": {{"{key}": {{"pad": "{pad}"}}}}}}"#
            );
            assert_eq!(
                Settings::from_backup(json.as_bytes()).err(),
                Some(tr!("This file is too large to be a settings backup.")),
                "{key}"
            );
        }
    }

    #[test]
    fn unknown_data_keys_skip_and_broken_known_sections_fail_whole_file() {
        let future = Settings::from_backup(
            br#"{"app": "Lily", "version": 1, "settings": {"look": "dark"}, "data": {"future": [1]}}"#,
        )
        .unwrap();
        assert!(future.data.is_none());
        assert_eq!(
            Settings::default().with_backup(future.settings).look,
            Look::Dark
        );

        for broken in [
            r#"{"app": "Lily", "version": 1, "settings": {"look": "dark"}, "data": {"episodes": "nope"}}"#,
            r#"{"app": "Lily", "version": 1, "settings": {"look": "dark"}, "data": "nope"}"#,
            r#"{"app": "Lily", "version": 1, "settings": {"look": "dark"}, "data": {"locals": 42}}"#,
            r#"{"app": "Lily", "version": 1, "settings": {"look": "dark"}, "data": {"replay": 42}}"#,
            r#"{"app": "Lily", "version": 1, "settings": {"look": "dark"}, "data": {"lyrics": "bad"}}"#,
            r#"{"app": "Lily", "version": 1, "settings": {"look": "dark"}, "data": {"versions": [1]}}"#,
        ] {
            assert_eq!(
                Settings::from_backup(broken.as_bytes()).err(),
                Some(tr!("This file isn't a Lily settings backup.")),
                "{broken}"
            );
        }
    }

    #[test]
    fn newer_version_beats_incompatible_data_and_empty_settings() {
        for json in [
            r#"{"app": "Lily", "version": 2, "settings": {}, "data": {"episodes": "nope"}}"#,
            r#"{"app": "Lily", "version": 2, "settings": {"look": "dark"}, "data": [1, 2, 3]}"#,
        ] {
            assert_eq!(
                Settings::from_backup(json.as_bytes()).err(),
                Some(tr!("This backup is from a newer version of Lily.")),
                "{json}"
            );
        }

        for empty in [
            r#"{"app": "Lily", "version": 1, "settings": {}}"#,
            r#"{"app": "Lily", "version": 1, "settings": {"unknown_key": 1}}"#,
        ] {
            assert_eq!(
                Settings::from_backup(empty.as_bytes()).err(),
                Some(tr!(
                    "This backup has no settings this version of Lily can use."
                )),
                "{empty}"
            );
        }
    }

    #[test]
    fn selective_backup_round_trips_all_five_sections_and_portable_settings() {
        let dir = std::env::temp_dir().join(format!("lily-backup-full-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("backup.json");

        let mut settings = Settings {
            scrobble_percent: 75,
            lastfm_love: true,
            avoid_queue_duplicates: true,
            tap_keeps_queue: true,
            start_page: StartPage::Library,
            keep_screen_on: KeepScreenOn::Lyrics,
            fill_censored_lyrics: false,
            ..Default::default()
        };
        settings
            .hidden_from_listen_again
            .hide(&Card::bare(CardKind::Song, "hid1", "Hidden Song"));

        let mut locals = LocalLibrary::default();
        locals.create("Road trip", vec![track("v1", "Song 1")]);

        let mut replay = Replay::default();
        let when = time::OffsetDateTime::from_unix_timestamp(1_750_000_000).unwrap();
        replay.record(&track("v1", "Song 1"), Duration::from_secs(180), when);

        let mut lyrics = LyricsPicks::default();
        lyrics.set(
            "v1",
            Pick {
                source: Some(Source::KuGou),
                tenths: 5,
                ..Default::default()
            },
        );

        let mut versions = Versions::default();
        versions.pick_at(track("v2", "Clean"), track("v1", "Orig"), 1_750_000_000);

        let mut episodes = Episodes::default();
        episodes.leave("ep1", 95.0, 600.0, true);
        episodes.set_speed("show1", Some(1.5));

        let data = BackupData {
            locals: Some(locals.clone()),
            replay: Some(replay),
            lyrics: Some(lyrics.clone()),
            versions: Some(versions.clone()),
            episodes: Some(episodes.clone()),
        };
        assert!(!data.is_empty());
        assert_eq!(data.sections(), BackupSection::ALL);
        for section in BackupSection::ALL {
            assert!(!section.title().is_empty());
        }

        settings.write_backup(&path, Some(&data)).unwrap();
        let parsed = Settings::read_backup(&path).unwrap();
        assert_eq!(Settings::default().with_backup(parsed.settings), settings);

        let restored = parsed.data.unwrap();
        assert_eq!(restored.sections(), BackupSection::ALL);
        assert_eq!(restored.locals.as_ref(), Some(&locals));
        let restored_replay = restored.replay.as_ref().unwrap();
        assert!(!restored_replay.is_empty());
        assert_eq!(restored_replay.since(), Some(1_750_000_000));
        assert_eq!(restored.lyrics.as_ref(), Some(&lyrics));
        assert_eq!(
            restored.lyrics.as_ref().unwrap().get("v1"),
            lyrics.get("v1")
        );
        assert_eq!(restored.versions.as_ref(), Some(&versions));
        assert_eq!(restored.episodes.as_ref(), Some(&episodes));
        let restored_episodes = restored.episodes.as_ref().unwrap();
        assert_eq!(restored_episodes.place("ep1"), Some(95.0));
        assert_eq!(restored_episodes.speed("show1"), Some(1.5));

        // writing with None or an empty BackupData leaves the "data" key out
        let plain = dir.join("plain.json");
        settings
            .write_backup(&plain, Some(&BackupData::default()))
            .unwrap();
        assert!(
            !std::fs::read_to_string(&plain)
                .unwrap()
                .contains("\"data\"")
        );
        let parsed_plain = Settings::read_backup(&plain).unwrap();
        assert!(parsed_plain.data.is_none());

        // read_backup also transparently accepts gzip-compressed backup files
        let gz_path = dir.join("backup-gz.json");
        super::super::try_write_json_gz(&gz_path, &settings.backup_envelope(Some(&data))).unwrap();
        let parsed_gz = Settings::read_backup(&gz_path).unwrap();
        assert_eq!(
            Settings::default().with_backup(parsed_gz.settings),
            settings
        );
        assert_eq!(parsed_gz.data.unwrap().sections(), BackupSection::ALL);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
