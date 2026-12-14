//! Matches the user's own FLAC and `.m4a` files to YouTube songs locally.
//! Built from the folders' scan so no file name ever leaves this PC.

use std::{
    collections::{HashMap, HashSet},
    sync::{Mutex, PoisonError},
};

use super::{Library, Song, tags};
use crate::{
    api::{Track, lyrics::matching},
    settings::local_matches::{LocalMatches, MatchOverride},
};

struct File {
    path: String,
    /// Precomputed normalized artist credits (`matching::credits`) for fast matching.
    artist_credits: Box<[Box<str>]>,
    /// The album's name as `matching::parts` has it, empty for none.
    album: String,
    secs: u32,
    /// FLAC or ALAC, preferred over lossy AAC when both match a song.
    lossless: bool,
    /// How much louder than YouTube's reference it is, by YouTube's measure,
    /// from its ReplayGain track gain, which aims 4 dB under that.
    loudness: Option<f32>,
}

/// Each local file by manual video ID override or by title and version parts,
/// so a song checks manual overrides first, then only files that may hold it.
pub struct Matches {
    manual: HashMap<String, Vec<File>>,
    files: HashMap<(String, u32), Vec<File>>,
    /// Files that didn't answer in time, as on a share gone to sleep since
    /// it was read, passed over until the folders are read again.
    stalled: Mutex<HashSet<String>>,
}

impl Matches {
    /// Indexes FLAC and `.m4a` files from `library` alongside manual overrides.
    pub fn with_overrides(library: &Library, overrides: &LocalMatches) -> Self {
        let mut manual: HashMap<String, Vec<File>> = HashMap::new();
        let mut files: HashMap<_, Vec<File>> = HashMap::new();
        for (path, (_, song)) in &library.files {
            // Those in a folder that is away aren't listed, nor played.
            if !library.away.is_empty() && library.away.iter().any(|dir| path.starts_with(dir)) {
                continue;
            }
            let Some(Song {
                track,
                gain,
                lossless,
                ..
            }) = song
            else {
                continue;
            };
            let is_lossless = *lossless || tags::is_flac(path);
            let loudness = gain.map(|db| -(db + 4.0));
            match overrides.get(&track.id) {
                Some(MatchOverride::Unmatched) => continue,
                Some(MatchOverride::Matched(m)) => {
                    manual.entry(m.video_id.clone()).or_default().push(File {
                        path: track.id.clone(),
                        artist_credits: Box::default(),
                        album: String::new(),
                        secs: track.duration.unwrap_or(0),
                        lossless: is_lossless,
                        loudness,
                    });
                }
                None => {
                    if let Some(secs) = track.duration
                        && (tags::is_flac(path) || tags::is_m4a(path))
                    {
                        let artist_credits: Box<[Box<str>]> = match track.artists.as_slice() {
                            [] => Box::default(),
                            [only] => matching::credits(&only.name)
                                .into_iter()
                                .map(String::into_boxed_str)
                                .collect(),
                            _ => matching::credits(&track.artist_names())
                                .into_iter()
                                .map(String::into_boxed_str)
                                .collect(),
                        };
                        files
                            .entry(matching::parts(&track.title))
                            .or_default()
                            .push(File {
                                path: track.id.clone(),
                                artist_credits,
                                album: album(track),
                                secs,
                                lossless: is_lossless,
                                loudness,
                            });
                    }
                }
            }
        }
        Self {
            manual,
            files,
            stalled: Mutex::default(),
        }
    }

    /// Finds a song's local file and loudness, checking manual overrides first.
    /// Auto-match checks title, artist and ±3 s length, preferring lossless and album match.
    pub fn find(&self, song: &Track) -> Option<(&str, Option<f32>)> {
        if !self.manual.is_empty()
            && let Some(picked) = self.manual.get(&song.id)
        {
            let stalled = self.stalled.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(file) = picked
                .iter()
                .filter(|f| stalled.is_empty() || !stalled.contains(&f.path))
                .min_by_key(|f| {
                    (
                        !f.lossless,
                        song.duration.map_or(0, |d| f.secs.abs_diff(d)),
                        f.path.as_str(),
                    )
                })
            {
                return Some((file.path.as_str(), file.loudness));
            }
        }
        // A video's sound is its own.
        if song.video || self.files.is_empty() {
            return None;
        }
        let secs = song.duration?;
        let candidates = self.files.get(&matching::parts(&song.title))?;
        let stalled = self.stalled.lock().unwrap_or_else(PoisonError::into_inner);
        let mut best: Option<&File> = None;
        let mut song_credits: Option<Vec<String>> = None;
        let mut song_album: Option<String> = None;
        for f in candidates {
            if f.secs.abs_diff(secs) > 3
                || f.artist_credits.is_empty()
                || (!stalled.is_empty() && stalled.contains(&f.path))
            {
                continue;
            }
            let ours = song_credits.get_or_insert_with(|| {
                song.artists
                    .iter()
                    .flat_map(|a| matching::credits(&a.name))
                    .collect()
            });
            if !ours
                .iter()
                .any(|name| f.artist_credits.iter().any(|c| c.as_ref() == name.as_str()))
            {
                continue;
            }
            best = match best {
                None => Some(f),
                Some(cur) => {
                    let target_album = song_album.get_or_insert_with(|| album(song));
                    let f_key = (
                        !f.lossless,
                        f.album != *target_album,
                        f.secs.abs_diff(secs),
                        f.path.as_str(),
                    );
                    let cur_key = (
                        !cur.lossless,
                        cur.album != *target_album,
                        cur.secs.abs_diff(secs),
                        cur.path.as_str(),
                    );
                    Some(if f_key < cur_key { f } else { cur })
                }
            };
        }
        best.map(|f| (f.path.as_str(), f.loudness))
    }

    /// Passes over the file at `path` from now on.
    pub fn stall(&self, path: &str) {
        (self.stalled.lock().unwrap_or_else(PoisonError::into_inner)).insert(path.to_owned());
    }
}

fn album(track: &Track) -> String {
    matching::parts(track.album_name()).0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::ArtistRef;

    fn track(id: &str, title: &str, artist: &str, album: &str, secs: u32) -> Track {
        Track {
            id: id.into(),
            title: title.into(),
            artists: vec![ArtistRef {
                id: None,
                name: artist.into(),
            }],
            album: Some((album.into(), album.into())),
            duration: Some(secs),
            ..Default::default()
        }
    }

    #[test]
    fn finds_the_song_on_its_album_first() {
        let mut library = Library {
            away: [r"C:\Away".into()].into(),
            ..Default::default()
        };
        for track in [
            track(r"C:\M\hits.flac", "Song", "The Band", "Greatest Hits", 200),
            track(r"C:\M\album.flac", "Song", "The Band", "Album", 203),
            track(r"C:\M\album.mp3", "Song", "The Band", "Album", 200),
            track(r"C:\Away\album.flac", "Song", "The Band", "Album", 201),
            track(r"C:\M\other.flac", "Song", "Other Band", "Album", 200),
            track(r"C:\M\live.flac", "Song (Live)", "The Band", "Album", 200),
            track(r"C:\M\clean.flac", "Song (Clean)", "The Band", "Album", 200),
        ] {
            let song = Song {
                by: String::new(),
                disc: 0,
                cover: false,
                lossless: track.id.ends_with(".flac"),
                gain: (track.id == r"C:\M\album.flac").then_some(-7.5),
                track,
            };
            let path = song.track.id.clone().into();
            library.files.insert(path, (Default::default(), Some(song)));
        }
        let files = Matches::with_overrides(&library, &LocalMatches::default());
        let song = |title: &str, artist: &str, album: &str, secs| Track {
            id: "dQw4w9WgXcQ".into(),
            ..track("", title, artist, album, secs)
        };
        let find = |song: Track| files.find(&song).map(|(path, db)| (path.to_owned(), db));
        assert_eq!(
            find(song("Song", "The Band - Topic", "Album", 201)),
            Some((r"C:\M\album.flac".into(), Some(3.5))),
            "not the one away, and as loud as its ReplayGain says"
        );
        assert_eq!(
            find(song("Song", "The Band", "Single", 201)),
            Some((r"C:\M\hits.flac".into(), None)),
            "off its album, the nearest in length"
        );
        assert_eq!(
            find(song("Song (Clean)", "The Band", "Album", 200)),
            Some((r"C:\M\clean.flac".into(), None))
        );
        // Too long, then by someone else.
        assert_eq!(find(song("Song", "The Band", "Album", 210)), None);
        assert_eq!(find(song("Song", "Someone", "Album", 200)), None);
        let video = Track {
            video: true,
            ..song("Song", "The Band", "Album", 200)
        };
        assert_eq!(find(video), None);
        files.stall(r"C:\M\album.flac");
        assert_eq!(
            find(song("Song", "The Band", "Album", 201)),
            Some((r"C:\M\hits.flac".into(), None)),
            "one that stalled is passed over"
        );
    }

    #[test]
    fn matches_m4a_and_prefers_lossless_over_aac() {
        let mut library = Library::default();
        let mut add = |id: &str, title: &str, album_name: &str, secs: u32, lossless: bool| {
            let song = Song {
                by: String::new(),
                disc: 0,
                cover: false,
                lossless,
                gain: None,
                track: track(id, title, "The Band", album_name, secs),
            };
            library
                .files
                .insert(id.into(), (Default::default(), Some(song)));
        };
        add(r"C:\M\aac-only.m4a", "Only AAC", "Album", 200, false);
        add(r"C:\M\both-aac.m4a", "Both", "Album", 200, false);
        add(r"C:\M\both-alac.m4a", "Both", "Hits", 201, true);
        add(r"C:\M\flac-vs-aac.m4a", "Two", "Album", 200, false);
        add(r"C:\M\flac-vs-aac.flac", "Two", "Hits", 202, true);

        let files = Matches::with_overrides(&library, &LocalMatches::default());
        let song = |title: &str, album_name: &str| Track {
            id: "dQw4w9WgXcQ".into(),
            ..track("", title, "The Band", album_name, 200)
        };
        assert_eq!(
            files.find(&song("Only AAC", "Album")).map(|(p, _)| p),
            Some(r"C:\M\aac-only.m4a")
        );
        assert_eq!(
            files.find(&song("Both", "Album")).map(|(p, _)| p),
            Some(r"C:\M\both-alac.m4a"),
            "ALAC lossless beats AAC even off-album"
        );
        assert_eq!(
            files.find(&song("Two", "Album")).map(|(p, _)| p),
            Some(r"C:\M\flac-vs-aac.flac"),
            "FLAC lossless beats AAC"
        );
    }

    #[test]
    fn manual_overrides_run_before_auto_matching_and_unmatched_stays_clear() {
        use crate::settings::local_matches::ManualMatch;

        let mut library = Library::default();
        let mut add = |id: &str, title: &str, secs: u32, lossless: bool| {
            let song = Song {
                by: String::new(),
                disc: 0,
                cover: false,
                lossless,
                gain: Some(-6.0),
                track: track(id, title, "The Band", "Album", secs),
            };
            library
                .files
                .insert(id.into(), (Default::default(), Some(song)));
        };
        add(r"C:\M\vinyl.flac", "Vinyl Rip", 240, true);
        add(r"C:\M\auto.flac", "Song", 200, true);

        let mut overrides = LocalMatches::default();
        // Bind a different-length vinyl rip by hand, and clear the bad auto-match.
        overrides.set_match(
            r"C:\M\vinyl.flac",
            ManualMatch {
                video_id: "dQw4w9WgXcQ".into(),
                title: "Song".into(),
                artist: "The Band".into(),
            },
        );
        overrides.set_unmatched(r"C:\M\auto.flac");

        let files = Matches::with_overrides(&library, &overrides);
        let target = Track {
            id: "dQw4w9WgXcQ".into(),
            ..track("", "Song", "The Band", "Album", 200)
        };
        assert_eq!(
            files.find(&target),
            Some((r"C:\M\vinyl.flac", Some(2.0))),
            "manual override wins despite length and title difference"
        );
        // Another video ID with the same title must not auto-match the cleared file.
        let other = Track {
            id: "abcdefghijk".into(),
            ..track("", "Song", "The Band", "Album", 200)
        };
        assert_eq!(
            files.find(&other),
            None,
            "cleared file is never auto-matched"
        );

        // Deterministic tie-breaking and no 0-second bias when `song.duration` is `None`.
        let mut tied_lib = Library::default();
        for (path, secs) in [(r"C:\M\b.flac", 10), (r"C:\M\a.flac", 240)] {
            let song = Song {
                by: String::new(),
                disc: 0,
                cover: false,
                lossless: true,
                gain: None,
                track: track(path, "T", "The Band", "Album", secs),
            };
            tied_lib
                .files
                .insert(path.into(), (Default::default(), Some(song)));
        }
        let mut tied_ov = LocalMatches::default();
        for path in [r"C:\M\b.flac", r"C:\M\a.flac"] {
            tied_ov.set_match(
                path,
                ManualMatch {
                    video_id: "dQw4w9WgXcQ".into(),
                    title: "T".into(),
                    artist: "The Band".into(),
                },
            );
        }
        let tied = Matches::with_overrides(&tied_lib, &tied_ov);
        let no_duration = Track {
            id: "dQw4w9WgXcQ".into(),
            duration: None,
            ..Track::default()
        };
        assert_eq!(
            tied.find(&no_duration).map(|(p, _)| p),
            Some(r"C:\M\a.flac"),
            "None duration breaks ties deterministically by path, not shortest length"
        );
    }
}
