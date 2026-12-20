//! The user's own music: the audio files in the folders they add, with the
//! title, artists, album and cover art their tags give.

use std::{
    collections::{HashMap, HashSet},
    path::{Component, Path, PathBuf},
    sync::{
        PoisonError, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use serde::{Deserialize, Serialize};

use crate::api::{ArtistRef, Track};

pub mod cache;
mod matches;
mod tags;
mod watcher;

pub use matches::Matches;
use tags::{Tags, is_audio, read_song, song};
pub use tags::{artwork, lyrics};
pub use watcher::{Watcher, watch};

/// `FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM`, both set on folders such
/// as `$RECYCLE.BIN` that hold no music of the user's. System alone is often
/// set on an album's folder to give it a picture.
#[cfg(windows)]
#[cfg(windows)]
const HIDDEN_AND_SYSTEM: u32 = 0x2 | 0x4;
/// `FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS`, on a file OneDrive keeps online
/// only, which reading would download.
#[cfg(windows)]
#[cfg(windows)]
const ONLINE_ONLY: u32 = 0x0040_0000;

static FOLDERS: RwLock<Vec<PathBuf>> = RwLock::new(Vec::new());
// Process-wide scan revision so reloading `Library` after an idle drop never resets it to 0.
static NEXT_REVISION: AtomicU64 = AtomicU64::new(1);

/// The folders `owns` allows, kept in step with the settings.
pub fn set_folders(folders: &[PathBuf]) {
    *FOLDERS.write().unwrap_or_else(PoisonError::into_inner) = folders.to_vec();
}

pub fn folders() -> Vec<PathBuf> {
    FOLDERS
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// Whether `path` is in a folder the user added. Paths anywhere else, as
/// YouTube's data might hold, are never read, so no share they didn't pick
/// is reached.
pub fn owns(path: &Path) -> bool {
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return false;
    }
    (FOLDERS.read().unwrap_or_else(PoisonError::into_inner))
        .iter()
        .any(|folder| path.starts_with(folder))
}

/// Which of the local tracks `paths` have lost their files: missing while
/// the folder they're in is there, so an unplugged drive or a sleeping share
/// loses nothing. Blocking.
pub fn gone(paths: HashSet<String>) -> HashSet<String> {
    if paths.is_empty() {
        return paths;
    }
    gone_from(paths, &folders())
}

fn gone_from(mut paths: HashSet<String>, folders: &[PathBuf]) -> HashSet<String> {
    let reachable: Vec<&PathBuf> = folders
        .iter()
        .filter(|f| matches!(f.try_exists(), Ok(true)))
        .collect();
    paths.retain(|path| {
        let path = Path::new(path);
        reachable.iter().any(|f| path.starts_with(f)) && matches!(path.try_exists(), Ok(false))
    });
    paths
}

/// The folders to list, without those inside another, which are listed with it.
fn roots(folders: &[PathBuf]) -> Vec<PathBuf> {
    let mut roots = folders.to_vec();
    roots.sort();
    roots.dedup_by(|inner, outer| inner.starts_with(outer));
    roots
}

fn library_path() -> PathBuf {
    crate::settings::data_dir().join("local.json")
}

/// Bumped when scans read new tags, forcing older entries to be re-read:
/// 1 adds FLAC play length/gain; 2 adds `.m4a` codec, gapless length and gain.
const VERSION: u32 = 2;

/// A file as read, with what its track sorts and shares a cover by.
struct Song {
    track: Track,
    /// The album artist, or else the track's own.
    by: String,
    disc: u16,
    cover: bool,
    /// Lossless codec (FLAC or ALAC), preferred over lossy AAC when matching.
    lossless: bool,
    /// Its ReplayGain track gain, in dB.
    gain: Option<f32>,
}

mod compact_files {
    use std::{
        collections::HashMap,
        fmt,
        path::{Path, PathBuf},
        time::Duration,
    };

    use serde::{
        Deserialize, Deserializer, Serialize, Serializer,
        de::{MapAccess, SeqAccess, Visitor},
        ser::SerializeMap,
    };

    use super::{ArtistRef, Song, Track};

    fn is_zero_u16(v: &u16) -> bool {
        *v == 0
    }

    struct CompactDuration(Duration);

    impl Serialize for CompactDuration {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let nanos = self.0.subsec_nanos();
            if nanos == 0 {
                serializer.serialize_u64(self.0.as_secs())
            } else {
                (self.0.as_secs(), nanos).serialize(serializer)
            }
        }
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "lowercase")]
    enum DurationField {
        Secs,
        Nanos,
        #[serde(other)]
        Other,
    }

    impl<'de> Deserialize<'de> for CompactDuration {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct DurationVisitor;

            impl<'de> Visitor<'de> for DurationVisitor {
                type Value = CompactDuration;

                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a duration as seconds, [secs, nanos], or {secs, nanos}")
                }

                fn visit_u64<E: serde::de::Error>(self, secs: u64) -> Result<Self::Value, E> {
                    Ok(CompactDuration(Duration::from_secs(secs)))
                }

                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                    let secs = seq
                        .next_element::<u64>()?
                        .ok_or_else(|| serde::de::Error::invalid_length(0, &self))?;
                    let nanos = seq.next_element::<u32>()?.unwrap_or(0);
                    Ok(CompactDuration(Duration::new(secs, nanos)))
                }

                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    let mut secs = None;
                    let mut nanos = None;
                    while let Some(key) = map.next_key::<DurationField>()? {
                        match key {
                            DurationField::Secs => secs = Some(map.next_value::<u64>()?),
                            DurationField::Nanos => nanos = Some(map.next_value::<u32>()?),
                            DurationField::Other => {
                                let _ = map.next_value::<serde::de::IgnoredAny>()?;
                            }
                        }
                    }
                    let secs = secs.ok_or_else(|| serde::de::Error::missing_field("secs"))?;
                    Ok(CompactDuration(Duration::new(secs, nanos.unwrap_or(0))))
                }
            }

            deserializer.deserialize_any(DurationVisitor)
        }
    }

    #[derive(Serialize)]
    struct CompactSong<'a> {
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<&'a str>,
        t: &'a str,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        a: Vec<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        al: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        d: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        n: Option<u16>,
        #[serde(skip_serializing_if = "Option::is_none")]
        by: Option<&'a str>,
        #[serde(skip_serializing_if = "is_zero_u16")]
        dc: u16,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        c: bool,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        l: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        g: Option<f32>,
    }

    impl<'a> CompactSong<'a> {
        fn from_song(path: &Path, song: &'a Song) -> Self {
            let id =
                (path.to_str() != Some(song.track.id.as_str())).then_some(song.track.id.as_str());
            let by_matches_artists = match song.track.artists.as_slice() {
                [only] => song.by == only.name,
                _ => song.by == song.track.artist_names(),
            };
            let by = (!by_matches_artists).then_some(song.by.as_str());
            Self {
                id,
                t: song.track.title.as_str(),
                a: song.track.artists.iter().map(|a| a.name.as_str()).collect(),
                al: song.track.album.as_ref().map(|(_, name)| name.as_str()),
                d: song.track.duration,
                n: song.track.track_nr,
                by,
                dc: song.disc,
                c: song.cover,
                l: song.lossless,
                g: song.gain,
            }
        }
    }

    #[derive(Deserialize)]
    struct RawSong {
        // Legacy v2 format
        track: Option<Track>,
        #[serde(default)]
        disc: u16,
        #[serde(default)]
        cover: bool,
        #[serde(default)]
        lossless: bool,
        gain: Option<f32>,
        // Shared across legacy and compact formats
        by: Option<String>,
        // Compact format
        id: Option<String>,
        t: Option<String>,
        #[serde(default)]
        a: Vec<String>,
        al: Option<String>,
        d: Option<u32>,
        n: Option<u16>,
        #[serde(default)]
        dc: u16,
        #[serde(default)]
        c: bool,
        #[serde(default)]
        l: bool,
        g: Option<f32>,
    }

    impl RawSong {
        fn into_song(self, path: &Path) -> Song {
            if let Some(track) = self.track {
                let by = self.by.unwrap_or_else(|| track.artist_names());
                return Song {
                    track,
                    by,
                    disc: self.disc,
                    cover: self.cover,
                    lossless: self.lossless,
                    gain: self.gain,
                };
            }
            let id = self
                .id
                .unwrap_or_else(|| path.to_str().unwrap_or_default().to_owned());
            let track = Track {
                id,
                title: self.t.unwrap_or_default(),
                artists: self
                    .a
                    .into_iter()
                    .map(|name| ArtistRef { id: None, name })
                    .collect(),
                album: self.al.map(|name| (name.clone(), name)),
                duration: self.d,
                track_nr: self.n,
                ..Default::default()
            };
            let by = self.by.unwrap_or_else(|| track.artist_names());
            Song {
                track,
                by,
                disc: self.dc,
                cover: self.c,
                lossless: self.l,
                gain: self.g,
            }
        }
    }

    pub(super) fn serialize<S: Serializer>(
        files: &HashMap<PathBuf, (Duration, Option<Song>)>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(files.len()))?;
        for (path, (modified, song)) in files {
            let entry = (
                CompactDuration(*modified),
                song.as_ref().map(|s| CompactSong::from_song(path, s)),
            );
            map.serialize_entry(path, &entry)?;
        }
        map.end()
    }

    type FilesMap = HashMap<PathBuf, (Duration, Option<Song>)>;

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<FilesMap, D::Error> {
        struct FilesVisitor;

        impl<'de> Visitor<'de> for FilesVisitor {
            type Value = FilesMap;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a map of local file paths to cached songs")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut access: M) -> Result<Self::Value, M::Error> {
                let mut map = HashMap::with_capacity(access.size_hint().unwrap_or(0));
                while let Some((path, (CompactDuration(modified), raw))) =
                    access.next_entry::<PathBuf, (CompactDuration, Option<RawSong>)>()?
                {
                    let song = raw.map(|r| r.into_song(&path));
                    map.insert(path, (modified, song));
                }
                Ok(map)
            }
        }

        deserializer.deserialize_map(FilesVisitor)
    }
}

/// Each file's song by path, with its modified time since 1970 when read, so
/// a scan reads only new or changed files. One that won't open is kept as
/// `None`, so it isn't tried again until it changes.
#[derive(Default, Serialize, Deserialize)]
pub struct Library {
    #[serde(default)]
    version: u32,
    #[serde(with = "compact_files")]
    files: HashMap<PathBuf, (Duration, Option<Song>)>,
    /// The online-only files the last scan listed, which `files` leaves out.
    #[serde(skip)]
    online: HashSet<String>,
    /// The folders the last scan couldn't list, whose files it left out.
    #[serde(skip)]
    away: HashSet<PathBuf>,
    /// Counts the scans that found a change, so a list shown can tell it's old.
    #[serde(skip)]
    revision: u64,
}

impl Library {
    pub fn load() -> Self {
        Self::load_from(&library_path())
    }

    fn load_from(path: &Path) -> Self {
        let mut library = crate::settings::read_json::<Self>(path)
            .unwrap_or_default()
            .upgraded();
        library.revision = NEXT_REVISION.load(Ordering::Acquire);
        library
    }

    /// Without the files an older version read, so they're read again.
    fn upgraded(mut self) -> Self {
        if self.version < 1 {
            self.files.retain(|path, _| !tags::is_flac(path));
        }
        if self.version < VERSION {
            self.files.retain(|path, _| !tags::is_m4a(path));
            self.version = VERSION;
        }
        self
    }

    pub fn save(&self) {
        if let Err(e) = crate::settings::try_write_json_gz(&library_path(), self) {
            log::warn!("could not save the local files: {e}");
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The tracks in `folders` and below, by album artist, album, disc and
    /// track number, and whether any file was new, changed or gone. Blocking.
    pub fn scan(&mut self, folders: &[PathBuf]) -> (Vec<Track>, bool) {
        let mut surviving = HashSet::with_capacity(self.files.len());
        let mut to_read = Vec::new();
        let mut away = HashSet::new();
        // Listed by name and not kept, so they're read once downloaded.
        let mut online = Vec::new();
        let mut changed = false;
        let roots = roots(folders);
        let mut dirs = roots.clone();
        while let Some(dir) = dirs.pop() {
            let entries = match std::fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(e) => {
                    log::debug!("could not list a music folder: {e}");
                    // An unplugged drive or a sleeping share keeps what was
                    // read of it, so it isn't all read again once it's back.
                    if roots.contains(&dir) && self.files.keys().any(|p| p.starts_with(&dir)) {
                        away.insert(dir);
                    }
                    continue;
                }
            };
            for entry in entries.flatten() {
                // Links aren't followed, so a loop of them can't trap the scan.
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if kind.is_dir() {
                    if !crate::platform::fs::hidden(&entry.path()) {
                        dirs.push(entry.path());
                    }
                    continue;
                }
                if !kind.is_file() {
                    continue;
                }
                let file_name = entry.file_name();
                if !is_audio(Path::new(&file_name)) {
                    continue;
                }
                let Ok(metadata) = entry.metadata() else {
                    continue;
                };
                let path = entry.path();
                // Paths that aren't Unicode can't be a track's ID.
                if path.to_str().is_none() {
                    continue;
                }
                let Ok(modified) = metadata.modified() else {
                    continue;
                };
                // A file dated before 1970 reads as 1970.
                let modified =
                    (modified.duration_since(SystemTime::UNIX_EPOCH)).unwrap_or_default();
                if let Some((at, _)) = self.files.get(&path)
                    && *at == modified
                {
                    surviving.insert(path);
                    continue;
                }
                if crate::platform::fs::online_only(&path) {
                    online.extend(song(&path, Tags::default(), false, false, None));
                    continue;
                }
                to_read.push((path, modified));
            }
        }

        // Update `self.files` in-place: drop gone/replaced entries, then insert newly read ones.
        let before_len = self.files.len();
        self.files.retain(|path, _| {
            surviving.contains(path) || away.iter().any(|dir| path.starts_with(dir))
        });
        changed |= self.files.len() != before_len;
        // Read on this thread, as the panic hook aborts on any unnamed thread.
        for (path, modified) in to_read {
            match read_song(&path) {
                Ok(song) => {
                    changed = true;
                    self.files.insert(path, (modified, song));
                }
                // Not kept, so it's tried again next time.
                Err(e) => log::debug!("could not read an audio file: {e}"),
            }
        }

        let online_now: HashSet<String> = online.iter().map(|s| s.track.id.clone()).collect();
        // Their songs aren't listed while they're away, nor kept in `files`.
        changed |= online_now != self.online || away != self.away;
        self.online = online_now;
        self.away = away;
        if changed {
            self.revision = NEXT_REVISION.fetch_add(1, Ordering::AcqRel) + 1;
        }
        let songs = self.files.iter().filter_map(|(path, (_, s))| {
            if !self.away.is_empty() && self.away.iter().any(|dir| path.starts_with(dir)) {
                return None;
            }
            s.as_ref()
        });
        let tracks = tracks(songs.chain(&online));
        (tracks, changed)
    }
}

/// `songs` in order as tracks.
fn tracks<'a>(songs: impl Iterator<Item = &'a Song>) -> Vec<Track> {
    let mut songs: Vec<&Song> = songs.collect();
    songs.sort_by_cached_key(|&s| {
        (
            s.by.to_lowercase(),
            s.track.album_name().to_lowercase(),
            s.disc,
            s.track.track_nr,
            s.track.title.to_lowercase(),
            // So files alike keep their places from one scan to the next.
            s.track.id.as_str(),
        )
    });
    let mut tracks = Vec::with_capacity(songs.len());
    let same_album = |a: &&Song, b: &&Song| {
        a.track.album.is_some() && a.by == b.by && a.track.album == b.track.album
    };
    for album in songs.chunk_by(same_album) {
        // One file's cover for the whole album, so it is read and decoded once.
        let cover = album.iter().find(|s| s.cover).map(|s| s.track.id.clone());
        tracks.extend(album.iter().map(|s| Track {
            thumb: cover.clone(),
            ..s.track.clone()
        }));
    }
    tracks
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A 16-bit WAV of interleaved `samples`.
    pub(crate) fn write_wav(path: &Path, samples: &[f32], rate: u32, channels: u16) {
        let data: Vec<u8> = samples
            .iter()
            .flat_map(|s| ((s * 32_767.0) as i16).to_le_bytes())
            .collect();
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + data.len() as u32).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend(1u16.to_le_bytes()); // PCM
        wav.extend(channels.to_le_bytes());
        wav.extend(rate.to_le_bytes());
        wav.extend((rate * 2 * u32::from(channels)).to_le_bytes());
        wav.extend((2 * channels).to_le_bytes());
        wav.extend(16u16.to_le_bytes());
        wav.extend(b"data");
        wav.extend((data.len() as u32).to_le_bytes());
        wav.extend(data);
        std::fs::write(path, wav).unwrap();
    }

    /// Samples per frame of `flac`.
    pub(crate) const FLAC_BLOCK: usize = 4096;
    /// Bytes before the first frame of `flac` without comments, and in each frame.
    pub(crate) const FLAC_HEAD: usize = 42;
    pub(crate) const FLAC_FRAME: usize = 6 + 1 + 2 * FLAC_BLOCK + 2;

    /// An 8 kHz, 16-bit mono FLAC of `samples`, a whole number of frames of
    /// them stored verbatim, with no MD5, tagged with any `comments`.
    pub(crate) fn flac(samples: &[i16], comments: &[&str]) -> Vec<u8> {
        fn crc(bytes: &[u8], width: u32, poly: u32) -> u32 {
            let top = 1 << (width - 1);
            bytes.iter().fold(0, |mut crc, &b| {
                crc ^= u32::from(b) << (width - 8);
                for _ in 0..8 {
                    crc = crc << 1 ^ if crc & top != 0 { poly } else { 0 };
                }
                crc & ((1 << width) - 1)
            })
        }
        let mut out = b"fLaC".to_vec();
        // STREAMINFO, 34 bytes, last without comments: fixed block sizes, frame sizes unknown.
        out.extend([u8::from(comments.is_empty()) << 7, 0, 0, 34]);
        out.extend((FLAC_BLOCK as u16).to_be_bytes().repeat(2));
        out.extend([0; 6]);
        let info = 8_000u64 << 44 | 15 << 36 | samples.len() as u64;
        out.extend(info.to_be_bytes());
        out.extend([0; 16]);
        if !comments.is_empty() {
            // A Vorbis comment block with no vendor.
            let mut block = [0; 4].to_vec();
            block.extend((comments.len() as u32).to_le_bytes());
            for comment in comments {
                block.extend((comment.len() as u32).to_le_bytes());
                block.extend(comment.as_bytes());
            }
            out.push(0x84);
            out.extend(&(block.len() as u32).to_be_bytes()[1..]);
            out.extend(block);
        }
        for (n, block) in samples.chunks(FLAC_BLOCK).enumerate() {
            assert!(block.len() == FLAC_BLOCK && n < 128);
            let start = out.len();
            // 4096 samples at 8 kHz, mono, 16-bit, then the frame's number.
            out.extend([0xFF, 0xF8, 0xC4, 0x08, n as u8]);
            out.push(crc(&out[start..], 8, 0x07) as u8);
            out.push(0x02);
            out.extend(block.iter().flat_map(|s| s.to_be_bytes()));
            out.extend((crc(&out[start..], 16, 0x8005) as u16).to_be_bytes());
        }
        out
    }

    /// The file's length to the second, as its tags are read.
    pub(crate) fn secs(path: &Path) -> Option<u32> {
        read_song(path).ok()??.track.duration
    }

    #[test]
    fn reads_an_untagged_file_by_its_name() {
        let dir = std::env::temp_dir().join(format!("lily-untagged-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("Some Song.wav");
        write_wav(&path, &[0.0; 16_000], 8_000, 1);
        let (tracks, _) = Library::default().scan(std::slice::from_ref(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
        let [track] = tracks.as_slice() else {
            panic!("one track, found {}", tracks.len());
        };
        assert_eq!(track.id, path.to_str().unwrap());
        assert_eq!(track.title, "Some Song");
        assert_eq!(track.duration, Some(2));
        assert!(track.artists.is_empty() && track.album.is_none());
        assert_eq!(track.thumb, None, "no cover to read");
    }

    fn tagged(id: &str, by: &str, album: Option<&str>, disc: u16, nr: u16, cover: bool) -> Song {
        Song {
            track: Track {
                id: id.into(),
                album: album.map(|a| (a.into(), a.into())),
                track_nr: Some(nr),
                ..Default::default()
            },
            by: by.into(),
            disc,
            cover,
            lossless: false,
            gain: None,
        }
    }

    #[test]
    fn orders_albums_by_disc_and_shares_their_cover() {
        let songs = [
            tagged("2-1", "Band", Some("Album"), 2, 1, true),
            tagged("1-2", "Band", Some("Album"), 1, 2, false),
            tagged("1-1", "band", Some("Album"), 1, 1, false),
            tagged("loose", "Band", None, 0, 1, true),
            tagged("plain", "Band", None, 0, 2, false),
        ];
        let tracks = tracks(songs.iter());
        let order: Vec<_> = tracks
            .iter()
            .map(|t| (t.id.as_str(), t.thumb.as_deref()))
            .collect();
        assert_eq!(
            order,
            [
                ("loose", Some("loose")),
                ("plain", None),
                // Named differently, so not the same album's cover.
                ("1-1", None),
                ("1-2", Some("2-1")),
                ("2-1", Some("2-1")),
            ]
        );
    }

    // Asserts Windows' own behaviour (collation, Win32 error codes, file
    // sharing, drive letters or the bundled Win32 sort keys); off Windows the
    // behaviour under it does not exist to assert.
    #[cfg(windows)]
    #[test]
    fn owns_only_the_folders_added() {
        set_folders(&[PathBuf::from(r"C:\Music")]);
        assert!(owns(Path::new(r"C:\Music\Band\a.mp3")));
        assert!(!owns(Path::new(r"C:\Music\..\Windows\win.ini")));
        assert!(!owns(Path::new(r"C:\Musicals\a.mp3")));
        assert!(!owns(Path::new(r"\\host\share\a.jpg")));
        assert!(!owns(Path::new("//yt3.ggpht.com/a")));
    }

    #[test]
    fn a_file_is_gone_only_from_a_folder_still_there() {
        let dir = std::env::temp_dir().join(format!("lily-gone-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("here.wav"), b"").unwrap();
        let unplugged = dir.with_extension("unplugged");
        let path = |p: &Path| p.to_str().unwrap().to_owned();
        let paths = HashSet::from([
            path(&dir.join("here.wav")),
            path(&dir.join("deleted.wav")),
            path(&unplugged.join("away.wav")),
        ]);
        let gone = gone_from(paths, &[dir.clone(), unplugged]);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(gone, HashSet::from([path(&dir.join("deleted.wav"))]));
    }

    // Asserts Windows' own behaviour (collation, Win32 error codes, file
    // sharing, drive letters or the bundled Win32 sort keys); off Windows the
    // behaviour under it does not exist to assert.
    #[cfg(windows)]
    #[test]
    fn a_local_track_never_passes_for_a_youtube_one() {
        let track = Track {
            id: r"C:\Music\ab.mp3".into(),
            album: Some(("Album".into(), "Album".into())),
            ..Default::default()
        };
        assert!(track.is_local());
        assert!(!crate::api::is_video_id(&track.id));
        assert_eq!(track.album_id(), None, "no YouTube album to open");
        let youtube = Track {
            id: "dQw4w9WgXcQ".into(),
            ..Default::default()
        };
        assert!(!youtube.is_local());
        assert!(crate::api::is_video_id(&youtube.id));
    }

    #[test]
    fn an_older_versions_flacs_and_m4as_are_read_again() {
        let file = |name: &str| (PathBuf::from(name), (Duration::ZERO, None));
        let old = Library {
            files: HashMap::from([
                file(r"C:\M\a.FLAC"),
                file(r"C:\M\b.mp3"),
                file(r"C:\M\c.m4a"),
            ]),
            ..Default::default()
        };
        let library = old.upgraded();
        assert_eq!(library.version, VERSION);
        assert_eq!(
            library.files.keys().collect::<Vec<_>>(),
            [Path::new(r"C:\M\b.mp3")]
        );
        // Upgrading from v1 keeps already-scanned FLACs and only re-reads .m4a files.
        let v1 = Library {
            version: 1,
            files: HashMap::from([file(r"C:\M\a.flac"), file(r"C:\M\c.M4A")]),
            ..Default::default()
        }
        .upgraded();
        assert_eq!(
            v1.files.keys().collect::<Vec<_>>(),
            [Path::new(r"C:\M\a.flac")]
        );
        let again = Library {
            files: HashMap::from([file(r"C:\M\a.flac"), file(r"C:\M\c.m4a")]),
            ..library
        };
        assert_eq!(again.upgraded().files.len(), 2, "read once");
    }

    #[test]
    fn rescans_only_what_changed() {
        let dir = std::env::temp_dir().join(format!("lily-local-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("inner")).unwrap();
        // Not audio, so it reads as nothing and is kept as such.
        std::fs::write(dir.join("inner").join("broken.mp3"), b"not audio").unwrap();
        std::fs::write(dir.join("cover.jpg"), b"jpeg").unwrap();
        let mut library = Library::default();
        let folders = [dir.clone(), dir.join("inner")];
        assert_eq!(library.scan(&folders), (Vec::new(), true));
        assert_eq!(library.files.len(), 1, "found once, though in two folders");
        assert_eq!(library.scan(&folders), (Vec::new(), false), "nothing new");
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            library.scan(&folders),
            (Vec::new(), true),
            "its songs aren't listed while it's away"
        );
        assert_eq!(
            library.files.len(),
            1,
            "a folder that is away keeps its files"
        );
        std::fs::create_dir_all(dir.join("inner")).unwrap();
        assert_eq!(library.scan(&folders), (Vec::new(), true));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(library.files.is_empty(), "a file gone is forgotten");
    }

    #[test]
    fn reloaded_library_keeps_monotonic_revision() {
        let dir = std::env::temp_dir().join(format!("lily-rev-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let json = dir.join("local.json");
        let wav = dir.join("one.wav");
        write_wav(&wav, &[0.0; 8_000], 8_000, 1);

        let mut first = Library::load_from(&json);
        let initial = first.revision();
        assert!(initial >= 1);
        let (_, changed) = first.scan(std::slice::from_ref(&dir));
        assert!(changed);
        let after_first = first.revision();
        assert!(after_first > initial);
        crate::settings::save_json(&json, &first, "test local files");
        drop(first);

        let mut reloaded = Library::load_from(&json);
        assert!(reloaded.revision() >= after_first);
        let rev_before = reloaded.revision();
        let (_, changed_again) = reloaded.scan(std::slice::from_ref(&dir));
        assert!(!changed_again);
        assert_eq!(reloaded.revision(), rev_before);

        write_wav(&dir.join("two.wav"), &[0.0; 8_000], 8_000, 1);
        let (_, changed_new) = reloaded.scan(std::slice::from_ref(&dir));
        assert!(changed_new);
        assert!(reloaded.revision() > rev_before);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
