//! Playlists from elsewhere: a CSV file (Google Takeout's YouTube Music
//! playlists, or Exportify's Spotify ones) read into rows, each a video ID or
//! a title and artist to search for.

use std::{borrow::Cow, collections::HashMap, fs::File, io::Read, path::Path};

use crate::{http::percent_decode, i18n::tr, launch::Link};

use super::{
    ArtistRef, Result, Track,
    export::starts_formula,
    is_video_id,
    lyrics::matching::{all_artists, same_album, same_edition, same_name, same_song},
    parse::seconds,
};

/// YouTube's playlist limit.
pub const MAX_ROWS: usize = 5000;
/// Far above any real export.
const MAX_FILE: u64 = 10_000_000;
/// Longer is junk, kept out of searches.
const MAX_FIELD: usize = 500;
/// Wider is no table, and costs a string per comma.
const MAX_FIELDS: usize = 1000;
/// Older Takeout files put the playlist's details above the songs' header.
const HEADER_WITHIN: usize = 20;

/// A playlist's song, by video ID or a title and artist to search.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ImportRow {
    pub title: String,
    pub artist: String,
    /// Empty if none.
    pub album: String,
    /// Seconds, only from a column of known unit.
    pub duration: Option<f64>,
    pub video_id: Option<String>,
}

impl ImportRow {
    /// None without an ID or a title and artist, or with an overlong field.
    pub fn checked(
        title: String,
        artist: String,
        album: String,
        duration: Option<f64>,
        video_id: Option<String>,
    ) -> Option<Self> {
        let named = !title.is_empty() && !artist.is_empty();
        let short = [&title, &artist, &album]
            .iter()
            .all(|f| f.len() <= MAX_FIELD);
        ((video_id.is_some() || named) && short).then(|| Self {
            title,
            artist,
            album,
            // Under a day, so a junk length can't overflow.
            duration: duration.filter(|&d| d > 0.0 && d < 86_400.0),
            video_id,
        })
    }

    /// As the file has it, the ID empty without one.
    pub fn track(&self) -> Track {
        let id = self.video_id.clone().unwrap_or_default();
        Track {
            title: if self.title.is_empty() {
                id.clone()
            } else {
                self.title.clone()
            },
            id,
            artists: (!self.artist.is_empty())
                .then(|| ArtistRef {
                    id: None,
                    name: self.artist.clone(),
                })
                .into_iter()
                .collect(),
            duration: self.duration.map(|d| d.round() as u32),
            ..Default::default()
        }
    }

    pub fn query(&self) -> String {
        format!("{} {}", self.title, self.artist)
    }

    /// The same edition among `songs`: by length, the closest within 3 s,
    /// else the first on the same album or by every artist named.
    pub fn song<'a>(&self, songs: &'a [Track]) -> Option<&'a Track> {
        let (title, artist) = (self.title.as_str(), self.artist.as_str());
        let mut editions = songs.iter().filter(|s| same_edition(&s.title, title));
        if let Some(duration) = self.duration {
            let gap = |s: &Track| {
                s.duration
                    .map_or(f64::MAX, |d| (f64::from(d) - duration).abs())
            };
            // The first of equally close ones, as the search ranks them.
            return editions
                .filter(|s| same_song(s, title, artist, Some(duration)))
                .reduce(|best, s| if gap(s) < gap(best) { s } else { best });
        }
        let album = self.album.as_str();
        editions.find(|s| {
            let on_album = !album.is_empty() && !s.album_name().is_empty();
            same_name(s, title, artist)
                // Spotify often files songs under a single or compilation.
                && (on_album && same_album(s.album_name(), album) || all_artists(s, artist))
        })
    }
}

/// The file's rows, read whole only if within `MAX_FILE`; `true` with them
/// when the file held more than `MAX_ROWS`.
pub fn read(path: &Path) -> Result<(Vec<ImportRow>, bool)> {
    let mut data = Vec::new();
    File::open(path)
        .and_then(|file| file.take(MAX_FILE + 1).read_to_end(&mut data))
        .map_err(|e| tr!("Couldn't read the file: {}", e))?;
    if data.len() as u64 > MAX_FILE {
        return Err(tr!("The file is too big to be a playlist.").into());
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    Ok(match ext.as_deref() {
        Some("csv") => rows(&data),
        Some("m3u" | "m3u8") => lines(&data, true),
        _ => lines(&data, false),
    })
}

/// M3U entries, or plain lines of links or "Artist - Title", with whether
/// more than `MAX_ROWS` were left out.
fn lines(data: &[u8], m3u: bool) -> (Vec<ImportRow>, bool) {
    let text = decode_text(data);
    let mut rows = Vec::new();
    let mut info: Option<(Option<f64>, &str)> = None;
    for raw in text.split(['\n', '\r', '\u{0085}', '\u{2028}', '\u{2029}']) {
        let line = trim_blank(raw);
        if m3u && line.starts_with('#') {
            if let Some(body) = line.strip_prefix("#EXTINF:") {
                info = Some(extinf(body));
            }
            continue;
        }
        if line.is_empty() {
            continue;
        }
        let video_id = match Link::parse_web(line) {
            Some(Link::Song(id, _)) => Some(id),
            _ => None,
        };
        let (seconds, ext_name) = match info.take() {
            Some((seconds, name)) => (seconds, Some(name)),
            None => (None, None),
        };
        // A bare link stays nameless so its video ID shows.
        let name: Cow<'_, str> = if video_id.is_some() {
            Cow::Borrowed(ext_name.unwrap_or(""))
        } else if !m3u {
            Cow::Borrowed(line)
        } else {
            match ext_name {
                Some(name) if name.contains(" - ") => Cow::Borrowed(name),
                // A title alone takes the file's name only when that names the artist too.
                Some(name) => Some(file_name(line))
                    .filter(|file| file.contains(" - "))
                    .unwrap_or(Cow::Borrowed(name)),
                None => file_name(line),
            }
        };
        let name: &str = &name;
        let (artist, title) = name.split_once(" - ").unwrap_or(("", name));
        let Some(row) = ImportRow::checked(
            trim_blank(title).to_owned(),
            trim_blank(artist).to_owned(),
            String::new(),
            seconds,
            video_id,
        ) else {
            continue;
        };
        if rows.len() == MAX_ROWS {
            return (rows, true);
        }
        rows.push(row);
    }
    (rows, false)
}

fn trim_blank(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || c == '\u{FEFF}')
}

/// An `#EXTINF` line's length and name, past any attributes.
fn extinf(body: &str) -> (Option<f64>, &str) {
    let (head, name) = body.split_once(',').unwrap_or((body, ""));
    let seconds = head
        .split_whitespace()
        .next()
        .and_then(|s| s.parse::<f64>().ok());
    (seconds, name)
}

fn strip_file_name(path: &str) -> &str {
    let file = path
        .split(['/', '\\'])
        .rfind(|s| !s.is_empty())
        .unwrap_or(path);
    // Only a short run of letters and digits is an extension, so "Mr. Big" stays whole.
    match file.rsplit_once('.') {
        Some((stem, ext))
            if (1..=4).contains(&ext.len())
                && ext.bytes().all(|b| b.is_ascii_alphanumeric())
                && ext.bytes().any(|b| b.is_ascii_alphabetic()) =>
        {
            stem
        }
        _ => file,
    }
}

/// The "Artist - Title" stem of a path or `file://` URI.
fn file_name(line: &str) -> Cow<'_, str> {
    if line.contains("://") {
        Cow::Owned(strip_file_name(&percent_decode(line)).to_owned())
    } else {
        Cow::Borrowed(strip_file_name(line))
    }
}

/// Windows-1252's 0x80..=0x9F; the other bytes are the same code points.
const CP1252_EXTRA: [char; 32] = [
    '\u{20AC}', '\u{FFFD}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{FFFD}', '\u{017D}', '\u{FFFD}',
    '\u{FFFD}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{FFFD}', '\u{017E}', '\u{0178}',
];

/// The text of a file with a UTF-16 byte order mark, as spreadsheets save.
fn utf16(data: &[u8]) -> Option<String> {
    let (rest, unit) = match data {
        [0xFF, 0xFE, rest @ ..] => (rest, u16::from_le_bytes as fn([u8; 2]) -> u16),
        [0xFE, 0xFF, rest @ ..] => (rest, u16::from_be_bytes as fn([u8; 2]) -> u16),
        _ => return None,
    };
    let units: Vec<u16> = rest
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| unit(pair))
        .collect();
    Some(String::from_utf16_lossy(&units))
}

/// UTF-16 or UTF-8 text, else Windows-1252 as older players save lists.
fn decode_text(data: &[u8]) -> Cow<'_, str> {
    if let Some(text) = utf16(data) {
        return Cow::Owned(text);
    }
    match std::str::from_utf8(data) {
        Ok(text) => Cow::Borrowed(text),
        Err(_) => Cow::Owned(cp1252(data)),
    }
}

fn cp1252(data: &[u8]) -> String {
    (data.iter())
        .map(|&b| match b {
            0x80..=0x9F => CP1252_EXTRA[(b - 0x80) as usize],
            _ => b as char,
        })
        .collect()
}

/// The rows under the first header naming a video ID or a title and artist,
/// with whether more than `MAX_ROWS` were left out.
fn rows(data: &[u8]) -> (Vec<ImportRow>, bool) {
    let mut columns = None;
    let mut before = 0;
    let mut rows = Vec::new();
    let mut cut = false;
    let whole = each_record(data, |record| {
        let Some(found) = &columns else {
            columns = Columns::new(record);
            before += 1;
            return columns.is_some() || before < HEADER_WITHIN;
        };
        let Some(row) = found.row(record) else {
            return true;
        };
        if rows.len() == MAX_ROWS {
            cut = true;
            return false;
        }
        rows.push(row);
        true
    });
    // A record too wide means it isn't a playlist.
    if whole {
        (rows, cut)
    } else {
        (Vec::new(), false)
    }
}

/// The row indices of each search the rows need, in file order: one per
/// title and artist, rows with a video ID needing none.
pub fn searches(rows: &[ImportRow]) -> Vec<Vec<usize>> {
    let mut asking: HashMap<(&str, &str), usize> = HashMap::new();
    let mut searches: Vec<Vec<usize>> = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        if row.video_id.is_some() {
            continue;
        }
        let at = *asking.entry((&row.title, &row.artist)).or_insert_with(|| {
            searches.push(Vec::new());
            searches.len() - 1
        });
        searches[at].push(i);
    }
    searches
}

/// Each field's column, by name in any case.
struct Columns {
    video_id: Option<usize>,
    title: Option<usize>,
    artist: Option<usize>,
    album: Option<usize>,
    milliseconds: Option<usize>,
    clock: Option<usize>,
}

impl Columns {
    fn new(header: &[String]) -> Option<Self> {
        let keys: Vec<String> = header
            .iter()
            .map(|name| {
                (name.chars())
                    .filter(char::is_ascii_alphanumeric)
                    .map(|c| c.to_ascii_lowercase())
                    .collect()
            })
            .collect();
        let column = |names: &[&str]| keys.iter().position(|key| names.contains(&key.as_str()));
        let columns = Self {
            video_id: column(&["videoid"]),
            title: column(&[
                "trackname",
                "tracktitle",
                "title",
                "songtitle",
                "songname",
                "song",
                "name",
                "track",
            ]),
            artist: column(&[
                "artistnames",
                "artistname",
                "artistname1",
                "artist",
                "artists",
                "songartist",
            ]),
            album: column(&["albumname", "album", "albumtitle"]),
            milliseconds: column(&["trackdurationms", "durationms", "lengthms"]),
            clock: column(&["duration", "length", "time"]),
        };
        let named = columns.title.is_some() && columns.artist.is_some();
        (columns.video_id.is_some() || named).then_some(columns)
    }

    fn row(&self, record: &[String]) -> Option<ImportRow> {
        let field =
            |column: Option<usize>| column.and_then(|i| record.get(i)).map_or("", |f| f.trim());
        let video_id = Some(field(self.video_id))
            .filter(|id| is_video_id(id))
            .map(str::to_owned);
        let duration = (field(self.milliseconds).parse::<f64>().ok())
            .map(|ms| ms / 1000.0)
            .or_else(|| seconds(field(self.clock)).map(f64::from));
        ImportRow::checked(
            undefused(field(self.title)).to_owned(),
            // Exportify escapes commas within names.
            undefused(field(self.artist)).replace("\\,", ","),
            undefused(field(self.album)).to_owned(),
            duration,
            video_id,
        )
    }
}

/// A text cell without the apostrophe export puts before a formula, so
/// "'Til Tuesday" stays as it is.
fn undefused(cell: &str) -> &str {
    match cell.strip_prefix('\'') {
        Some(rest) if starts_formula(rest) => rest.trim(),
        _ => cell,
    }
}

/// The separator of the first line with any outside quotes: a semicolon when
/// it has more of them than commas, as decimal-comma spreadsheets save. Lines
/// with neither, such as a title above the header, are passed over.
fn separator(data: &[u8]) -> u8 {
    let (mut commas, mut semicolons, mut lines) = (0usize, 0usize, 0usize);
    // Quotes as `each_record` reads them: opened only at a field's start.
    let (mut quoted, mut empty, mut blank) = (false, true, true);
    let mut bytes = data.iter().copied().peekable();
    while let Some(b) = bytes.next() {
        if quoted {
            if b == b'"' && bytes.next_if_eq(&b'"').is_none() {
                quoted = false;
            } else {
                empty = false;
            }
            continue;
        }
        match b {
            b'"' if empty => quoted = true,
            b',' => commas += 1,
            b';' => semicolons += 1,
            b'\r' | b'\n' => {
                lines += usize::from(!blank);
                if commas + semicolons > 0 || lines >= HEADER_WITHIN {
                    break;
                }
                (empty, blank) = (true, true);
                continue;
            }
            _ => {}
        }
        empty = matches!(b, b',' | b';') || (b == b'"' && empty);
        blank = false;
    }
    if semicolons > commas { b';' } else { b',' }
}

/// Hands `take` each record of comma- or semicolon-separated `data`, read
/// tolerantly, until it answers false; false should a record be wider than `MAX_FIELDS`.
fn each_record(data: &[u8], mut take: impl FnMut(&[String]) -> bool) -> bool {
    if let Some(text) = utf16(data) {
        return each_record(text.as_bytes(), take);
    }
    let data = data.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(data);
    let sep = separator(data);
    let mut record: Vec<String> = Vec::new();
    let mut field = Vec::new();
    let mut quoted = false;
    let end_field = |record: &mut Vec<String>, field: &mut Vec<u8>| {
        // Field by field, so one stray byte can't turn the whole file into Windows-1252.
        record.push(std::str::from_utf8(field).map_or_else(|_| cp1252(field), str::to_owned));
        field.clear();
    };
    let mut bytes = data.iter().copied().peekable();
    while let Some(byte) = bytes.next() {
        if quoted {
            if byte != b'"' {
                field.push(byte);
            } else if bytes.next_if_eq(&b'"').is_some() {
                field.push(b'"');
            } else {
                quoted = false;
            }
            continue;
        }
        match byte {
            b'"' if field.is_empty() => quoted = true,
            b if b == sep => {
                if record.len() + 1 >= MAX_FIELDS {
                    return false;
                }
                end_field(&mut record, &mut field);
            }
            b'\r' | b'\n' => {
                if byte == b'\r' {
                    bytes.next_if_eq(&b'\n');
                }
                end_field(&mut record, &mut field);
                // Blank lines are passed over.
                if record != [""] && !take(&record) {
                    return true;
                }
                record.clear();
            }
            // A quote within a field is kept.
            _ => field.push(byte),
        }
    }
    end_field(&mut record, &mut field);
    if record != [""] {
        take(&record);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn records(text: &[u8]) -> Vec<Vec<String>> {
        let mut found = Vec::new();
        each_record(text, |r| {
            found.push(r.to_vec());
            true
        });
        found
    }

    #[test]
    fn reads_quoted_fields_and_any_line_ending() {
        let text = b"\xEF\xBB\xBFa,\"b, \"\"c\"\"\",d\r\n\r\n\"multi\nline\",e\"f\rlast,";
        assert_eq!(
            records(text),
            [
                vec!["a", "b, \"c\"", "d"],
                vec!["multi\nline", "e\"f"],
                vec!["last", ""],
            ]
        );
        assert!(records(b"").is_empty());
    }

    #[test]
    fn reads_utf16_and_refuses_what_is_too_wide() {
        let mut utf16 = vec![0xFF, 0xFE];
        utf16.extend("é,b\n".encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(records(&utf16), [vec!["é", "b"]]);
        let wide = ",".repeat(MAX_FIELDS);
        assert!(!each_record(wide.as_bytes(), |_| true));
    }

    #[test]
    fn reads_exportify_and_takeout_files() {
        let exportify = "Track URI,Track Name,Artist Name(s),Album Name,Track Duration (ms)\n\
            spotify:track:1,Get Lucky,\"Daft Punk,Pharrell Williams\",Random Access Memories,369626\n\
            spotify:track:2,\"Comma\\, Song\",\"Me\\, Myself\",,abc\n\
            spotify:track:3,,Nobody,,1000\n";
        let (rows, cut) = rows(exportify.as_bytes());
        assert!(!cut);
        assert_eq!(rows.len(), 2, "a row without a title is passed over");
        assert_eq!(rows[0].artist, "Daft Punk,Pharrell Williams");
        assert_eq!(rows[0].duration, Some(369.626));
        assert_eq!(rows[1].title, "Comma\\, Song", "only artists are escaped");
        assert_eq!(rows[1].artist, "Me, Myself");
        assert_eq!(rows[1].duration, None);

        let takeout = "Playlist Id,Channel Id,Time Created,Title\n\
            PLx,UCx,2020,Mine\n\
            \n\
            Video Id,Time Added\n\
            dQw4w9WgXcQ ,2020\n\
            not-an-id,2020\n";
        let (rows, _) = super::rows(takeout.as_bytes());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].video_id.as_deref(), Some("dQw4w9WgXcQ"));
        assert_eq!(rows[0].track().title, "dQw4w9WgXcQ");

        let clock = "Title,Artist,Duration\nSong,Band,3:21\n";
        assert_eq!(super::rows(clock.as_bytes()).0[0].duration, Some(201.0));
        assert!(super::rows(b"just,some\nwords,here\n").0.is_empty());
    }

    #[test]
    fn cuts_at_a_playlists_length() {
        let mut text = String::from("Title,Artist\n");
        for i in 0..=MAX_ROWS {
            text.push_str(&format!("Song {i},Band\n"));
        }
        let (rows, cut) = rows(text.as_bytes());
        assert_eq!(rows.len(), MAX_ROWS);
        assert!(cut);
    }

    #[test]
    fn searches_once_per_title_and_artist() {
        let row = |title: &str, album: &str| ImportRow {
            title: title.into(),
            artist: "Band".into(),
            album: album.into(),
            ..Default::default()
        };
        let id = ImportRow {
            video_id: Some("dQw4w9WgXcQ".into()),
            ..Default::default()
        };
        let rows = [row("A", ""), id, row("B", ""), row("A", "Hits")];
        assert_eq!(searches(&rows), [vec![0, 3], vec![2]]);
    }

    fn song(id: &str, title: &str, artists: &[&str], album: &str, seconds: u32) -> Track {
        Track {
            id: id.into(),
            title: title.into(),
            artists: (artists.iter())
                .map(|name| ArtistRef {
                    id: None,
                    name: (*name).into(),
                })
                .collect(),
            album: Some(("MPREb".into(), album.into())),
            duration: Some(seconds),
            ..Default::default()
        }
    }

    #[test]
    fn matches_the_closest_length_then_album_or_every_artist() {
        let songs = [
            song("8d", "Song (8D Audio)", &["Band"], "Hits", 200),
            song("far", "Song", &["Band"], "Hits", 202),
            song("near", "Song", &["Band"], "Hits", 200),
            song("guest", "Song", &["Band", "Guest"], "Single", 180),
        ];
        let row = |artist: &str, album: &str, duration| ImportRow {
            title: "Song".into(),
            artist: artist.into(),
            album: album.into(),
            duration,
            ..Default::default()
        };
        let id = |row: ImportRow| row.song(&songs).map(|s| s.id.as_str());
        assert_eq!(id(row("Band", "", Some(200.4))), Some("near"));
        assert_eq!(id(row("Band", "", Some(190.0))), None, "too far");
        assert_eq!(id(row("Band", "Hits (Deluxe)", None)), Some("far"));
        assert_eq!(id(row("Band, Guest", "Other", None)), Some("guest"));
        assert_eq!(id(row("Other", "", None)), None);
    }

    #[test]
    fn exports_read_back_as_the_same_songs() {
        let mut no_len = song("abcdefghijk", "No length", &["Band"], "", 0);
        no_len.album = None;
        no_len.duration = None;
        let mut defused = song("-CmadmM5cOk", "=SUM(1,2)", &["-minus"], "", 180);
        defused.album = None;
        let mut quoted = song("kJQP7kiw5Fk", "'=quoted", &["'Til Tuesday"], "", 200);
        quoted.album = None;
        let tracks = [
            song(
                "dQw4w9WgXcQ",
                "Never, \"Gonna\"\nGive",
                &["Rick", "Astley"],
                "Whenever",
                3725,
            ),
            no_len,
            defused,
            quoted,
        ];

        let mut csv_out = Vec::new();
        crate::api::export::csv(&tracks, &mut csv_out).unwrap();
        let (csv_rows, csv_cut) = rows(&csv_out);
        assert!(!csv_cut);
        assert_eq!(
            csv_rows,
            [
                ImportRow {
                    title: "Never, \"Gonna\"\nGive".into(),
                    artist: "Rick, Astley".into(),
                    album: "Whenever".into(),
                    duration: Some(3725.0),
                    video_id: Some("dQw4w9WgXcQ".into()),
                },
                ImportRow {
                    title: "No length".into(),
                    artist: "Band".into(),
                    album: String::new(),
                    duration: None,
                    video_id: Some("abcdefghijk".into()),
                },
                ImportRow {
                    title: "=SUM(1,2)".into(),
                    artist: "-minus".into(),
                    album: String::new(),
                    duration: Some(180.0),
                    video_id: Some("-CmadmM5cOk".into()),
                },
                ImportRow {
                    title: "'=quoted".into(),
                    artist: "'Til Tuesday".into(),
                    album: String::new(),
                    duration: Some(200.0),
                    video_id: Some("kJQP7kiw5Fk".into()),
                },
            ]
        );

        let mut m3u_out = Vec::new();
        crate::api::export::m3u8(&tracks, &mut m3u_out).unwrap();
        let (m3u_rows, m3u_cut) = lines(&m3u_out, true);
        assert!(!m3u_cut);
        assert_eq!(
            m3u_rows,
            [
                ImportRow {
                    title: "Never, \"Gonna\" Give".into(),
                    artist: "Rick, Astley".into(),
                    album: String::new(),
                    duration: Some(3725.0),
                    video_id: Some("dQw4w9WgXcQ".into()),
                },
                ImportRow {
                    title: "No length".into(),
                    artist: "Band".into(),
                    album: String::new(),
                    duration: None,
                    video_id: Some("abcdefghijk".into()),
                },
                ImportRow {
                    title: "=SUM(1,2)".into(),
                    artist: "-minus".into(),
                    album: String::new(),
                    duration: Some(180.0),
                    video_id: Some("-CmadmM5cOk".into()),
                },
                ImportRow {
                    title: "'=quoted".into(),
                    artist: "'Til Tuesday".into(),
                    album: String::new(),
                    duration: Some(200.0),
                    video_id: Some("kJQP7kiw5Fk".into()),
                },
            ]
        );
        // export adds one apostrophe before a formula, so one comes off
        for (cell, read) in [
            ("'=x", "=x"),
            ("''=x", "'=x"),
            ("'''=x", "''=x"),
            ("=x", "=x"),
            ("'Til Tuesday", "'Til Tuesday"),
        ] {
            assert_eq!(undefused(cell), read);
        }
    }

    #[test]
    fn reads_semicolon_files_by_their_header() {
        assert_eq!(
            records(b"Title;\"Art;ist\";Duration\n\"a; b\";\"c, d\";3,5\n"),
            [
                vec!["Title", "Art;ist", "Duration"],
                vec!["a; b", "c, d", "3,5"]
            ]
        );
        assert_eq!(
            records(b"\"a;b;c\",d\ne;f,g\n"),
            [vec!["a;b;c", "d"], vec!["e;f", "g"]]
        );
        assert_eq!(
            separator(b"My list\r\n\r\n\"Mix, vol. 2\"\nTitle;Artist;Album\n"),
            b';',
            "lines without one outside quotes are passed over"
        );
        assert_eq!(
            separator(b"12\" Mix;Artist;Album,x\n"),
            b';',
            "a quote mid-field opens nothing"
        );
        let (read, _) = rows(b"\xEF\xBB\xBFTitle;Artist;Duration\r\n\"Song, Live\";Band;3:45\r\n");
        assert_eq!(
            read,
            [ImportRow {
                title: "Song, Live".into(),
                artist: "Band".into(),
                duration: Some(225.0),
                ..Default::default()
            }]
        );
    }

    #[test]
    fn m3u_entries_by_name_path_uri_or_link() {
        let file = "\u{FEFF}#EXTM3U\n\
            #EXTINF:225 tvg-id=\"x\",Band - Song\n\
            \n\
            C:\\Music\\Whatever.mp3\n\
            Music/Other Band - Other Song.flac\n\
            file:///C:/Music/Daft%20Punk%20-%20Get%20Lucky.mp3\n\
            Music/ELO - Mr. Blue Sky\n\
            https://youtu.be/dQw4w9WgXcQ\n\
            m.youtube.com/watch?v=kJQP7kiw5Fk\n\
            lily://watch?v=9bZkp7q19f0\n\
            https://example.com/watch?v=dQw4w9WgXcQ\n\
            #EXTINF:-1,Untitled\n\
            song.mp3\n";
        let (parsed, cut) = lines(file.as_bytes(), true);
        assert!(!cut);
        assert_eq!(
            parsed,
            [
                ImportRow {
                    title: "Song".into(),
                    artist: "Band".into(),
                    duration: Some(225.0),
                    ..Default::default()
                },
                ImportRow {
                    title: "Other Song".into(),
                    artist: "Other Band".into(),
                    ..Default::default()
                },
                ImportRow {
                    title: "Get Lucky".into(),
                    artist: "Daft Punk".into(),
                    ..Default::default()
                },
                ImportRow {
                    title: "Mr. Blue Sky".into(),
                    artist: "ELO".into(),
                    ..Default::default()
                },
                ImportRow {
                    video_id: Some("dQw4w9WgXcQ".into()),
                    ..Default::default()
                },
                ImportRow {
                    video_id: Some("kJQP7kiw5Fk".into()),
                    ..Default::default()
                },
            ]
        );
    }

    #[test]
    fn plain_text_lines_decode_cp1252_and_cap_at_max_rows() {
        let plain = "\u{FEFF}Band - Song - Live\r\n\nJust a title\n# Hash - Tag\n";
        assert_eq!(
            lines(plain.as_bytes(), false),
            (
                vec![
                    ImportRow {
                        title: "Song - Live".into(),
                        artist: "Band".into(),
                        ..Default::default()
                    },
                    ImportRow {
                        title: "Tag".into(),
                        artist: "# Hash".into(),
                        ..Default::default()
                    },
                ],
                false,
            )
        );

        let mut western = b"Caf\xE9 - Se\xF1or\r\nThe \x80uro - Don\x92t Stop\x85".to_vec();
        assert_eq!(
            lines(&western, false).0,
            [
                ImportRow {
                    title: "Señor".into(),
                    artist: "Café".into(),
                    ..Default::default()
                },
                ImportRow {
                    title: "Don’t Stop…".into(),
                    artist: "The €uro".into(),
                    ..Default::default()
                },
            ]
        );
        western.clear();
        western.extend([0xFF, 0xFE]);
        western.extend("Café - Señor\n".encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(
            lines(&western, false).0,
            [ImportRow {
                title: "Señor".into(),
                artist: "Café".into(),
                ..Default::default()
            }]
        );

        let exact = "Band - Song\n".repeat(MAX_ROWS);
        let (rows, cut) = lines(exact.as_bytes(), false);
        assert_eq!((rows.len(), cut), (MAX_ROWS, false));
        let over = "Band - Song\n".repeat(MAX_ROWS + 1);
        let (rows, cut) = lines(over.as_bytes(), false);
        assert_eq!((rows.len(), cut), (MAX_ROWS, true));
    }

    #[test]
    fn read_dispatches_by_extension() {
        struct Scratch(std::path::PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = Scratch(
            std::env::temp_dir().join(format!("lily-import-dispatch-{}", std::process::id())),
        );
        std::fs::create_dir_all(&dir.0).unwrap();

        let csv_path = dir.0.join("list.CSV");
        std::fs::write(&csv_path, "Title,Artist\nSong,Band\n").unwrap();
        assert_eq!(read(&csv_path).unwrap().0[0].title, "Song");

        let m3u_path = dir.0.join("list.m3u");
        std::fs::write(&m3u_path, "#EXTM3U\nhttps://youtu.be/dQw4w9WgXcQ\n").unwrap();
        assert_eq!(
            read(&m3u_path).unwrap().0[0].video_id.as_deref(),
            Some("dQw4w9WgXcQ")
        );

        let m3u8_path = dir.0.join("list.M3U8");
        std::fs::write(&m3u8_path, "#EXTINF:200,Band - Song\nfoo.mp3\n").unwrap();
        assert_eq!(read(&m3u8_path).unwrap().0[0].duration, Some(200.0));

        let txt_path = dir.0.join("list.txt");
        std::fs::write(&txt_path, "# Hash - Tag\n").unwrap();
        assert_eq!(read(&txt_path).unwrap().0[0].artist, "# Hash");

        let plain_path = dir.0.join("playlist");
        std::fs::write(&plain_path, "Band - Song\n").unwrap();
        assert_eq!(read(&plain_path).unwrap().0[0].title, "Song");
    }

    #[test]
    fn text_links_extinf_titles_and_dotted_names() {
        let links = "https://youtu.be/dQw4w9WgXcQ\r\nmusic.youtube.com/watch?v=kJQP7kiw5Fk\n";
        let (linked, _) = lines(links.as_bytes(), false);
        let ids: Vec<_> = linked.iter().map(|row| row.video_id.as_deref()).collect();
        assert_eq!(ids, [Some("dQw4w9WgXcQ"), Some("kJQP7kiw5Fk")]);

        let m3u = "#EXTINF:225,Get Lucky\nD:\\Music\\Daft Punk - Get Lucky.mp3\n\
            Music/Band - Mr. Big\n\
            #EXTINF:200,Some Band - Some Song\nD:\\Music\\01.mp3\n\
            #EXTINF:180,Title Only\nD:\\Music\\02.mp3\n";
        let (parsed, _) = lines(m3u.as_bytes(), true);
        let named: Vec<_> = (parsed.iter())
            .map(|row| (row.artist.as_str(), row.title.as_str(), row.duration))
            .collect();
        assert_eq!(
            named,
            [
                ("Daft Punk", "Get Lucky", Some(225.0)),
                ("Band", "Mr. Big", None),
                ("Some Band", "Some Song", Some(200.0)),
            ]
        );
    }

    #[test]
    fn csv_fields_read_as_utf8_or_windows_1252_each() {
        let (read, _) = rows(b"Title,Artist\nCaf\xC3\xA9,Beyonc\xE9\n");
        assert_eq!(
            (read[0].title.as_str(), read[0].artist.as_str()),
            ("Caf\u{e9}", "Beyonc\u{e9}")
        );
    }
}
