//! Playlists written out for elsewhere: CSV for spreadsheets, JSON for
//! anything else. Lily's own import reads the CSV back.

use std::{
    borrow::Cow,
    io::{self, Write},
};

use serde::{Serialize, Serializer};

use super::{ArtistRef, Track, format_duration, is_video_id, link};

const CSV_HEADER: &[u8] = b"\xEF\xBB\xBFtitle,artists,album,duration,video id,url\r\n";

/// RFC 4180 with a BOM, so Excel reads it as UTF-8; a row at a time.
pub fn csv(tracks: &[Track], to: &mut impl Write) -> io::Result<()> {
    to.write_all(CSV_HEADER)?;
    let mut out = Vec::with_capacity(256);
    for track in tracks {
        out.clear();
        let duration = track.duration.map(format_duration).unwrap_or_default();
        let url = song_url(track).unwrap_or_default();
        let cells = [
            track.title.as_str(),
            &track.artist_names(),
            track.album_name(),
            &duration,
            &track.id,
            &url,
        ];
        for (i, cell) in cells.into_iter().enumerate() {
            if i > 0 {
                out.push(b',');
            }
            // Ids can start with '-', and import wants them as they are.
            push_cell(&mut out, cell, i < 3);
        }
        out.extend_from_slice(b"\r\n");
        to.write_all(&out)?;
    }
    Ok(())
}

/// One cell, quoted only when it must be. A leading apostrophe on `text`
/// stops a spreadsheet running it as a formula.
fn push_cell(out: &mut Vec<u8>, cell: &str, text: bool) {
    let quoted = cell.contains([',', '"', '\r', '\n']);
    if quoted {
        out.push(b'"');
    }
    // One already apostrophed gets another, so import's stripping gives it back whole.
    if text && starts_formula(cell) {
        out.push(b'\'');
    }
    for &b in cell.as_bytes() {
        if b == b'"' {
            out.push(b'"');
        }
        out.push(b);
    }
    if quoted {
        out.push(b'"');
    }
}

/// Whether a spreadsheet would run the cell as a formula, past any apostrophes
/// already defusing it.
pub(super) fn starts_formula(cell: &str) -> bool {
    (cell.trim_start_matches('\'')).starts_with(['=', '+', '-', '@', '\t', '\r'])
}

/// A list of songs, durations in seconds, serialised straight from `tracks`.
pub fn json(tracks: &[Track], to: &mut impl Write) -> io::Result<()> {
    serde_json::to_writer_pretty(to, &Songs(tracks)).map_err(io::Error::other)
}

struct Songs<'a>(&'a [Track]);

impl Serialize for Songs<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Song<'a> {
            title: &'a str,
            artists: Names<'a>,
            album: Option<&'a str>,
            duration: Option<u32>,
            video_id: &'a str,
            url: Option<String>,
        }
        s.collect_seq(self.0.iter().map(|t| Song {
            title: &t.title,
            artists: Names(&t.artists),
            album: t.album.as_ref().map(|(_, name)| name.as_str()),
            duration: t.duration,
            video_id: &t.id,
            url: song_url(t),
        }))
    }
}

/// Artists by name alone, written straight from the track.
struct Names<'a>(&'a [ArtistRef]);

impl Serialize for Names<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(self.0.iter().map(|a| &a.name))
    }
}

/// An extended M3U8 playlist, returning how many songs it holds, as one
/// with neither a video ID nor a file is left out.
pub fn m3u8(tracks: &[Track], to: &mut impl Write) -> io::Result<usize> {
    to.write_all(b"#EXTM3U\n")?;
    let mut out = Vec::with_capacity(256);
    let mut name = String::with_capacity(128);
    let mut written = 0;
    for track in tracks {
        let Some(location) = track_location(track) else {
            continue;
        };
        out.clear();
        name.clear();
        name.push_str(&track.artist_names());
        name.push_str(" - ");
        name.push_str(&track.title);
        let seconds = track.duration.map_or(-1i64, i64::from);
        write!(out, "#EXTINF:{seconds},")?;
        // Line breaks collapsed, so a title can't start an entry of its own.
        for (i, part) in name.split(is_newline).filter(|s| !s.is_empty()).enumerate() {
            if i > 0 {
                out.push(b' ');
            }
            out.extend_from_slice(part.as_bytes());
        }
        out.push(b'\n');
        out.extend_from_slice(location.as_bytes());
        out.push(b'\n');
        to.write_all(&out)?;
        written += 1;
    }
    Ok(written)
}

fn is_newline(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{0085}' | '\u{2028}' | '\u{2029}')
}

fn track_location(track: &Track) -> Option<Cow<'_, str>> {
    if let Some(url) = song_url(track) {
        Some(Cow::Owned(url))
    } else if track.is_local() && !track.id.chars().any(is_newline) {
        Some(Cow::Borrowed(track.id.as_str()))
    } else {
        None
    }
}

fn song_url(track: &Track) -> Option<String> {
    is_video_id(&track.id)
        .then(|| link("song", &track.id))
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(id: &str, title: &str, artists: &[&str], album: Option<&str>) -> Track {
        Track {
            id: id.into(),
            title: title.into(),
            artists: (artists.iter())
                .map(|name| ArtistRef {
                    id: None,
                    name: (*name).into(),
                })
                .collect(),
            album: album.map(|name| ("MPREb_1".into(), name.into())),
            duration: Some(225),
            ..Default::default()
        }
    }

    #[test]
    fn writes_rfc_4180_csv_without_formulas() {
        let tracks = [
            song("dQw4w9WgXcQ", "Plain", &["A"], Some("LP")),
            song("kJQP7kiw5Fk", "Say \"hi\", then go", &["A", "B"], None),
            song("9bZkp7q19f0", "=HYPERLINK(\"x\")", &["-minus"], Some("@at")),
            song("abcdefghijk", "two\r\nlines", &["+plus"], None),
            song("-CmadmM5cOk", "Dash", &["A"], None),
        ];
        let mut out = Vec::new();
        csv(&tracks, &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        let rows: Vec<&str> = out.split_inclusive("\r\n").collect();
        assert_eq!(
            rows[0],
            "\u{feff}title,artists,album,duration,video id,url\r\n"
        );
        assert_eq!(
            rows[1],
            "Plain,A,LP,3:45,dQw4w9WgXcQ,https://music.youtube.com/watch?v=dQw4w9WgXcQ\r\n"
        );
        assert!(rows[2].starts_with(r#""Say ""hi"", then go","A, B",,3:45,"#));
        assert!(rows[3].starts_with(r#""'=HYPERLINK(""x"")",'-minus,'@at,"#));
        assert!(out.contains(
            "\"two\r\nlines\",'+plus,,3:45,abcdefghijk,https://music.youtube.com/watch?v=abcdefghijk\r\n"
        ));
        assert!(
            out.ends_with(
                "Dash,A,,3:45,-CmadmM5cOk,https://music.youtube.com/watch?v=-CmadmM5cOk\r\n"
            ),
            "ids stay as they are"
        );
        let mut cell = Vec::new();
        push_cell(&mut cell, "\rx", true);
        assert_eq!(
            cell, b"\"'\rx\"",
            "a leading return is both quoted and defused"
        );
        for (text, written) in [
            ("=x", "'=x"),
            ("'=x", "''=x"),
            ("''=x", "'''=x"),
            ("'Til Tuesday", "'Til Tuesday"),
            ("Plain", "Plain"),
        ] {
            cell.clear();
            push_cell(&mut cell, text, true);
            assert_eq!(cell, written.as_bytes());
        }
    }

    #[test]
    fn writes_json_with_seconds_and_links() {
        let mut local = song(r"C:\Music\a.flac", "Local", &[], None);
        local.duration = None;
        let tracks = [song("dQw4w9WgXcQ", "Plain", &["A", "B"], Some("LP")), local];
        let written = |tracks: &[Track]| {
            let mut out = Vec::new();
            json(tracks, &mut out).unwrap();
            out
        };
        let read: serde_json::Value = serde_json::from_slice(&written(&tracks)).unwrap();
        assert_eq!(read[0]["title"], "Plain");
        assert_eq!(read[0]["artists"], serde_json::json!(["A", "B"]));
        assert_eq!(read[0]["album"], "LP");
        assert_eq!(read[0]["duration"], 225);
        assert_eq!(read[0]["video_id"], "dQw4w9WgXcQ");
        assert_eq!(
            read[0]["url"],
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ"
        );
        assert!(read[1]["url"].is_null(), "a file on this PC has no link");
        assert!(read[1]["duration"].is_null());
        assert_eq!(written(&[]), b"[]");
    }

    // Asserts Windows' own behaviour (collation, Win32 error codes, file
    // sharing, drive letters or the bundled Win32 sort keys); off Windows the
    // behaviour under it does not exist to assert.
    #[cfg(windows)]
    #[test]
    fn writes_m3u8_with_urls_local_paths_and_collapsed_newlines() {
        let mut unknown = song("abcdefghijk", "No length", &["Band"], None);
        unknown.duration = None;
        let tracks = [
            song(
                "dQw4w9WgXcQ",
                "Line\r\nBreak\u{0085}Next\u{2028}Para\u{2029}End",
                &["Rick", "Astley"],
                Some("LP"),
            ),
            unknown,
            song(r"C:\Music\a.flac", "Local", &["A"], None),
            song("C:\\Music\\bad\npath.flac", "Skip LF", &["A"], None),
            song("C:\\Music\\bad\rpath.flac", "Skip CR", &["A"], None),
            song("relative/song.mp3", "Skip relative", &["A"], None),
        ];
        let mut out = Vec::new();
        assert_eq!(m3u8(&tracks, &mut out).unwrap(), 3);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(
            text,
            "#EXTM3U\n\
             #EXTINF:225,Rick, Astley - Line Break Next Para End\n\
             https://music.youtube.com/watch?v=dQw4w9WgXcQ\n\
             #EXTINF:-1,Band - No length\n\
             https://music.youtube.com/watch?v=abcdefghijk\n\
             #EXTINF:225,A - Local\n\
             C:\\Music\\a.flac\n"
        );
        let mut empty = Vec::new();
        m3u8(&[], &mut empty).unwrap();
        assert_eq!(empty, b"#EXTM3U\n");
    }
}
