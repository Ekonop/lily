//! What a launch asks for, from the jump list, a command line or a `lily://` link.
//! A second launch hands its arguments to the running copy, which reads them here too.

use std::borrow::Cow;

use url::Url;

use crate::api::{Route, UPLOADED_ALBUM, UPLOADED_ARTIST, id_chars, is_video_id};

/// The most a launch's arguments may hold, in bytes, joined by `SEPARATOR`.
pub const MAX_LEN: usize = 2048;
/// What Windows' Run key starts Lily with at sign-in.
pub const AUTOSTART: &str = "--autostart";
/// After `AUTOSTART`, starts in the tray rather than with the window open.
pub const TRAY: &str = "--tray";
/// Never in a Windows argument.
const SEPARATOR: char = '\0';
/// Far past any search typed.
const MAX_QUERY: usize = 200;
/// Far past any playlist or channel ID.
const MAX_ID: usize = 64;
/// The longest sleep timer, 12 hours, from a launch or the player's own.
pub const MAX_SLEEP_MINUTES: u32 = 12 * 60;
/// Uploaded albums' and artists' browse IDs grow with their title.
const MAX_UPLOAD_ID: usize = 1024;
/// Hosts whose watch links name a video.
const WATCH_HOSTS: &[&str] = &[
    "music.youtube.com",
    "www.youtube.com",
    "youtube.com",
    "m.youtube.com",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// Empty for the search box, ready to type.
    Search(String),
    Downloads,
    /// A song or page to open, or None to play what is queued.
    Play(Option<Link>),
    /// Just the window, as a toast's click asks.
    Show,
    /// Started at sign-in; true to stay in the tray.
    Autostart(bool),
    LikedSongs,
    ShuffleDownloads,
    /// Likes the song playing, never taking a like back.
    Like,
    /// A sleep timer of this many minutes.
    Sleep(u32),
}

/// What a YouTube or YouTube Music link points at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Link {
    /// A song by its video ID, and the second to start at.
    Song(String, u32),
    /// A playlist's, album's or artist's page.
    Page(Route),
}

impl Link {
    /// A web link may come without its scheme, as pasted ones often do.
    pub fn parse(text: &str) -> Option<Self> {
        parse_link(text.trim(), true)
    }

    /// Never a `lily://` link, so an imported file or `lily://open` can't nest one.
    pub fn parse_web(text: &str) -> Option<Self> {
        parse_link(text.trim(), false)
    }
}

fn parse_link(text: &str, allow_lily: bool) -> Option<Link> {
    if text.is_empty() || text.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    // pasted links often come without a scheme, so try https:// when it looks like a host
    let url = match Url::parse(text) {
        Ok(url) => url,
        Err(_)
            if !text.contains("://")
                && text.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) =>
        {
            Url::parse(&format!("https://{text}")).ok()?
        }
        Err(_) => return None,
    };
    parse_url(&url, allow_lily)
}

fn parse_url(url: &Url, allow_lily: bool) -> Option<Link> {
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let host = url.host_str()?;
    let mut parts = url.path().split('/').filter(|s| !s.is_empty());
    let first = parts.next();
    let second = parts.next();
    if parts.next().is_some() {
        return None;
    }
    match url.scheme() {
        "http" | "https" => {
            if host == "youtu.be" {
                let id = first.filter(|_| second.is_none())?;
                return is_video_id(id).then(|| Link::Song(id.to_owned(), start(url)));
            }
            if !WATCH_HOSTS.contains(&host) {
                return None;
            }
            parse_destination(first?, second, url)
        }
        "lily" if allow_lily => match (host, first, second) {
            ("open", None, None) => match parse_link(&query(url, "url")?, false)? {
                // an unencoded inner link leaves its &t= on the outer query
                Link::Song(id, 0) => Some(Link::Song(id, start(url))),
                link => Some(link),
            },
            ("play", Some(id), None) => {
                is_video_id(id).then(|| Link::Song(id.to_owned(), start(url)))
            }
            (kind, id, None) => parse_destination(kind, id, url),
            _ => None,
        },
        _ => None,
    }
}

fn parse_destination(kind: &str, id: Option<&str>, url: &Url) -> Option<Link> {
    match (kind, id) {
        ("watch", None) => {
            let id = query(url, "v")?;
            is_video_id(&id).then(|| Link::Song(id.into_owned(), start(url)))
        }
        ("playlist", None) => {
            playlist_id(&query(url, "list")?).map(|id| Link::Page(Route::Playlist(id.to_owned())))
        }
        ("channel", Some(id)) if id.starts_with("UC") => {
            page_id(id).map(|id| Link::Page(Route::Artist(id.to_owned())))
        }
        ("browse", Some(id)) => parse_browse(id).map(Link::Page),
        _ => None,
    }
}

fn parse_browse(id: &str) -> Option<Route> {
    if let Some(id) = upload_id(id, UPLOADED_ALBUM) {
        return Some(Route::Album(id.to_owned()));
    }
    if let Some(id) = upload_id(id, UPLOADED_ARTIST) {
        return Some(Route::Artist(id.to_owned()));
    }
    let id = page_id(id)?;
    if id.starts_with("MPRE") {
        Some(Route::Album(id.to_owned()))
    } else if id.starts_with("UC") {
        Some(Route::Artist(id.to_owned()))
    } else if let Some(rest) = id.strip_prefix("VL") {
        playlist_id(rest).map(|id| Route::Playlist(id.to_owned()))
    } else if let Some(rest) = id.strip_prefix("MPSP") {
        page_id(rest).map(|id| Route::Podcast(id.to_owned()))
    } else {
        None
    }
}

fn query<'a>(url: &'a Url, key: &str) -> Option<Cow<'a, str>> {
    url.query_pairs()
        .find_map(|(k, value)| (k == key).then_some(value))
}

fn start(url: &Url) -> u32 {
    query(url, "t").and_then(|t| start_time(&t)).unwrap_or(0)
}

fn upload_id<'a>(id: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = id.strip_prefix(prefix)?;
    (!rest.is_empty() && id.len() <= MAX_UPLOAD_ID && id_chars(id)).then_some(id)
}

/// A playlist, album or channel ID, as only YouTube's characters may reach a request.
fn page_id(id: &str) -> Option<&str> {
    (!id.is_empty() && id.len() <= MAX_ID && id_chars(id)).then_some(id)
}

/// Mixes (`RD…`) have no page, but YouTube's curated `RDCLAK` playlists do.
fn playlist_id(id: &str) -> Option<&str> {
    page_id(id).filter(|id| !id.starts_with("RD") || id.starts_with("RDCLAK"))
}

/// A link's `t=`, as `90`, `90s` or `1h2m3s`.
fn start_time(t: &str) -> Option<u32> {
    let (mut total, mut number) = (0u32, None::<u32>);
    for c in t.chars() {
        let unit = match c {
            '0'..='9' => {
                let digit = c.to_digit(10)?;
                number = Some(number.unwrap_or(0).checked_mul(10)?.checked_add(digit)?);
                continue;
            }
            'h' => 3600,
            'm' => 60,
            's' => 1,
            _ => return None,
        };
        total = total.checked_add(number.take()?.checked_mul(unit)?)?;
    }
    // A bare number counts as seconds.
    total.checked_add(number.unwrap_or(0))
}

/// This launch's arguments, in the form a second launch hands over.
pub fn arguments() -> String {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    args.join(&SEPARATOR.to_string())
}

/// A `lily://` link Lily can't act on, which then neither starts nor focuses it.
pub fn is_bad_link(arguments: &str) -> bool {
    arguments
        .get(..5)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("lily:"))
        && Command::parse(arguments).is_none()
}

impl Command {
    /// None for anything else, or too long. Flags count only as the first argument, which the
    /// installer's `"%1"` makes a link's own `lily:` text, so no link can turn into a flag.
    pub fn parse(arguments: &str) -> Option<Self> {
        if arguments.len() > MAX_LEN {
            return None;
        }
        let mut args = arguments.split(SEPARATOR);
        match args.next()? {
            "--search" => {
                // Unquoted, a query comes as several arguments.
                let query = args.collect::<Vec<_>>().join(" ");
                let query = query.trim();
                (query.chars().count() <= MAX_QUERY && !query.chars().any(char::is_control))
                    .then(|| Self::Search(query.to_owned()))
            }
            "--downloads" => Some(Self::Downloads),
            "--play" => match args.next() {
                None => Some(Self::Play(None)),
                // A bare ID only here, as the search box takes words that look like one.
                Some(id) if is_video_id(id) => Some(Self::Play(Some(Link::Song(id.to_owned(), 0)))),
                Some(link) => Link::parse(link).map(|link| Self::Play(Some(link))),
            },
            AUTOSTART => Some(Self::Autostart(args.next() == Some(TRAY))),
            "--liked" => Some(Self::LikedSongs),
            "--shuffle-downloads" => Some(Self::ShuffleDownloads),
            // It writes to the account, so nothing may trail it.
            "--like" => args.next().is_none().then_some(Self::Like),
            "--sleep" => match (args.next(), args.next()) {
                // Digits only, as `parse` would take a leading `+`.
                (Some(minutes), None) if minutes.bytes().all(|b| b.is_ascii_digit()) => {
                    let minutes = minutes.parse::<u32>().ok();
                    minutes
                        .filter(|m| (1..=MAX_SLEEP_MINUTES).contains(m))
                        .map(Self::Sleep)
                }
                _ => None,
            },
            link if args.next().is_none() => Self::link(link),
            _ => None,
        }
    }

    /// A `lily://` link, the only argument the shell passes with one.
    fn link(link: &str) -> Option<Self> {
        if link.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return None;
        }
        let url = Url::parse(link).ok().filter(|url| url.scheme() == "lily")?;
        // Windows can add a trailing slash to a bare lily://show link
        if url.username().is_empty()
            && url.password().is_none()
            && url.host_str() == Some("show")
            && matches!(url.path(), "" | "/")
        {
            return Some(Self::Show);
        }
        parse_url(&url, true).map(|link| Self::Play(Some(link)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Option<Command> {
        Command::parse(&args.join("\0"))
    }

    #[test]
    fn reads_each_command() {
        assert_eq!(parse(&["--search"]), Some(Command::Search(String::new())));
        assert_eq!(
            parse(&["--search", " daft", "punk "]),
            Some(Command::Search("daft punk".into()))
        );
        assert_eq!(parse(&["--downloads"]), Some(Command::Downloads));
        assert_eq!(parse(&["--play"]), Some(Command::Play(None)));
        let song = |start| Some(Link::Song("dQw4w9WgXcQ".into(), start));
        assert_eq!(
            parse(&["--play", "dQw4w9WgXcQ"]),
            song(0).map(Some).map(Command::Play)
        );
        for link in [
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ&list=RDAMVM",
            "https://www.youtube.com/watch?feature=share&v=dQw4w9WgXcQ",
            "http://music.youtube.com/watch?v=dQw4w9WgXcQ",
            "http://www.youtube.com/watch?feature=share&v=dQw4w9WgXcQ",
            "m.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://music.youtube.com/watch/?v=dQw4w9WgXcQ",
            "https://youtu.be/dQw4w9WgXcQ?si=x",
            "youtu.be/dQw4w9WgXcQ",
            "youtu.be/dQw4w9WgXcQ/",
        ] {
            assert_eq!(Link::parse(link), song(0), "{link}");
            assert_eq!(Link::parse_web(link), song(0), "{link}");
            assert_eq!(parse(&["--play", link]), Some(Command::Play(song(0))));
        }
        let page = |route| Some(Command::Play(Some(Link::Page(route))));
        assert_eq!(
            parse(&["--play", "https://music.youtube.com/playlist?list=PLx-1_"]),
            page(Route::Playlist("PLx-1_".into()))
        );
        assert_eq!(parse(&[]), None);
        assert_eq!(parse(&["--quit"]), None);
        assert_eq!(parse(&["C:\\song.mp3"]), None);
    }

    #[test]
    fn refuses_what_isnt_a_song_or_a_search() {
        for song in [
            "dQw4w9WgXc",
            "dQw4w9WgXcQ/",
            "../../x/yz12",
            "ftp://music.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://music.youtube.com.evil.com/watch?v=dQw4w9WgXcQ",
            "https://music.youtube.com@evil.com/watch?v=dQw4w9WgXcQ",
            "https://evil.com@music.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://evil.com/watch?v=dQw4w9WgXcQ",
            "https://music.youtube.com/browse?v=dQw4w9WgXcQ",
            "https://music.youtube.com/watch?v=dQw4w9WgXcQx",
            "https://music.youtube.com/watch?v=dQw4w9WgXc%3F",
            "https://music.youtube.com/watch/extra?v=dQw4w9WgXcQ",
            "https://youtu.be/dQw4w9WgXcQ/x",
            "//music.youtube.com/watch?v=dQw4w9WgXcQ",
            "/music.youtube.com/watch?v=dQw4w9WgXcQ",
            "file:///C:/dQw4w9WgXcQ",
        ] {
            assert_eq!(parse(&["--play", song]), None, "{song}");
        }
        assert_eq!(parse(&["--search", "a\nb"]), None);
        assert_eq!(parse(&["--search", &"a".repeat(MAX_QUERY + 1)]), None);
        assert!(parse(&["--search", &"é".repeat(MAX_QUERY)]).is_some());
        let long = format!("--downloads\0{}", "a".repeat(MAX_LEN));
        assert_eq!(Command::parse(&long), None);
    }

    #[test]
    fn reads_autostart() {
        assert_eq!(parse(&["--autostart"]), Some(Command::Autostart(false)));
        assert_eq!(
            parse(&["--autostart", "--tray"]),
            Some(Command::Autostart(true))
        );
        assert_eq!(
            parse(&["--autostart", "x"]),
            Some(Command::Autostart(false))
        );
    }

    #[test]
    fn reads_shortcut_commands() {
        assert_eq!(parse(&["--liked"]), Some(Command::LikedSongs));
        assert_eq!(
            parse(&["--shuffle-downloads"]),
            Some(Command::ShuffleDownloads)
        );
        assert_eq!(parse(&["--like"]), Some(Command::Like));
        assert_eq!(parse(&["--like", "x"]), None);
        assert_eq!(parse(&["--sleep", "1"]), Some(Command::Sleep(1)));
        assert_eq!(parse(&["--sleep", "045"]), Some(Command::Sleep(45)));
        assert_eq!(parse(&["--sleep", "720"]), Some(Command::Sleep(720)));
        for args in [
            &["--sleep"][..],
            &["--sleep", ""],
            &["--sleep", "0"],
            &["--sleep", "721"],
            &["--sleep", "x"],
            &["--sleep", "+5"],
            &["--sleep", "-5"],
            &["--sleep", "5.5"],
            &["--sleep", " 5"],
            &["--sleep", "99999999999"],
            &["--sleep", "5", "6"],
        ] {
            assert_eq!(parse(args), None, "{args:?}");
        }
    }

    #[test]
    fn links_never_become_flags() {
        // As the shell would split a link with a space or a quote in it.
        for args in [
            &["lily://play/dQw4w9WgXcQ --like"][..],
            &["lily://play/dQw4w9WgXcQ", "--like"],
            &["lily://play/dQw4w9WgXcQ\"", "--like"],
            &["lily:", "--like", ""],
            &["lily:\\", "--like"],
            &["lily:--like"],
            &["lily:--sleep", "5"],
            &["LILY:--liked"],
            &["lily://like"],
            &["lily://liked"],
            &["lily://shuffle-downloads"],
            &["lily://sleep?m=5"],
            &["lily://sleep/5"],
            &["lily://open?url=--like"],
            &["lily://play/dQw4w9WgXcQ%20--like"],
            &["lily://play/dQw4w9WgXcQ%22%20--like"],
        ] {
            let joined = args.join("\0");
            assert_eq!(Command::parse(&joined), None, "{args:?}");
            assert!(is_bad_link(&joined), "{args:?}");
        }
    }

    #[test]
    fn reads_only_well_formed_links() {
        let play = Some(Command::Play(Some(Link::Song("dQw4w9WgXcQ".into(), 0))));
        for link in [
            "lily://play/dQw4w9WgXcQ",
            "lily://play/dQw4w9WgXcQ/",
            "LILY://play/dQw4w9WgXcQ",
            "lily://watch?v=dQw4w9WgXcQ",
            "lily://watch/?v=dQw4w9WgXcQ",
            "lily://open?url=https%3A%2F%2Fmusic.youtube.com%2Fwatch%3Fv%3DdQw4w9WgXcQ",
            "lily://open?url=https://music.youtube.com/watch?v=dQw4w9WgXcQ&list=RDAMVM",
            "lily://open/?url=https://youtu.be/dQw4w9WgXcQ",
        ] {
            assert_eq!(parse(&[link]), play, "{link}");
            assert_eq!(Link::parse_web(link), None, "web rejects {link}");
        }
        for (link, route) in [
            (
                "lily://open?url=https://music.youtube.com/playlist?list=PLx",
                Route::Playlist("PLx".into()),
            ),
            (
                "lily://playlist?list=PLabc",
                Route::Playlist("PLabc".into()),
            ),
            ("lily://browse/UCabc", Route::Artist("UCabc".into())),
            ("lily://browse/UCabc/", Route::Artist("UCabc".into())),
            ("lily://channel/UCabc", Route::Artist("UCabc".into())),
            ("lily://browse/MPRE123", Route::Album("MPRE123".into())),
            ("lily://browse/MPSPPLshow", Route::Podcast("PLshow".into())),
        ] {
            let expected = Link::Page(route);
            assert_eq!(
                parse(&[link]),
                Some(Command::Play(Some(expected.clone()))),
                "{link}"
            );
            assert_eq!(Link::parse(link), Some(expected), "{link}");
        }
        assert_eq!(parse(&["lily://show"]), Some(Command::Show));
        assert_eq!(parse(&["lily://show/"]), Some(Command::Show));
        for link in [
            "lily://show/x",
            "lily://PLAY/dQw4w9WgXcQ",
            "lily://play/dQw4w9WgXc",
            "lily://play/dQw4w9WgXcQ/x",
            "lily://play/%64Qw4w9WgXcQ",
            "lily://play/dQw4\nw9WgXcQ",
            "lily://play",
            "lily://watch/extra?v=dQw4w9WgXcQ",
            "lily://browse/MPREb_a/b",
            "lily://open?url=https://evil.com/watch?v=dQw4w9WgXcQ",
            "lily://open?url=lily%3A%2F%2Fwatch%3Fv%3DdQw4w9WgXcQ",
            "lily://open?url=lily://play/dQw4w9WgXcQ",
            "lily://open?url=lily://open?url=https://youtu.be/dQw4w9WgXcQ",
            "lily://open?url=dQw4w9WgXcQx",
            "lily://open/x?url=https://youtu.be/dQw4w9WgXcQ",
            "lily://open",
            "lily://settings",
            "lily://quit",
            "lily:play/dQw4w9WgXcQ",
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ",
        ] {
            assert_eq!(parse(&[link]), None, "{link}");
        }
        // The shell passes a link alone.
        assert_eq!(parse(&["lily://show", "--downloads"]), None);
        assert!(is_bad_link("LILY://quit"));
        assert!(is_bad_link("lily://show\0--downloads"));
        assert!(is_bad_link("lily://open?url=lily://watch?v=dQw4w9WgXcQ"));
        assert!(!is_bad_link("lily://show"));
        assert!(!is_bad_link("lily://watch?v=dQw4w9WgXcQ"));
        assert!(!is_bad_link("--downloads"));
        assert!(!is_bad_link("lil"));
    }

    #[test]
    fn reads_links_with_start_times_and_pages() {
        let song = |start| Some(Link::Song("dQw4w9WgXcQ".into(), start));
        for (link, start) in [
            ("https://youtu.be/dQw4w9WgXcQ?t=90", 90),
            ("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=1m30s", 90),
            (
                " https://music.youtube.com/watch?v=dQw4w9WgXcQ&t=1h0m5s ",
                3605,
            ),
            ("lily://watch?v=dQw4w9WgXcQ&t=45", 45),
            ("https://youtu.be/dQw4w9WgXcQ?t=junk", 0),
            ("https://youtu.be/dQw4w9WgXcQ?t=99999999999", 0),
        ] {
            assert_eq!(Link::parse(link), song(start), "{link}");
        }
        for (link, start) in [
            ("lily://open?url=https://youtu.be/dQw4w9WgXcQ&t=90", 90),
            (
                "lily://open?url=https://youtu.be/dQw4w9WgXcQ%3Ft%3D30&t=90",
                30,
            ),
            ("lily://open?url=https://youtu.be/dQw4w9WgXcQ&t=junk", 0),
        ] {
            assert_eq!(parse(&[link]), Some(Command::Play(song(start))), "{link}");
        }
        let page = |route| Some(Link::Page(route));
        for (link, route) in [
            (
                "https://music.youtube.com/browse/MPREb_abc",
                Route::Album("MPREb_abc".into()),
            ),
            (
                "music.youtube.com/browse/MPREb_K8qWMWVqXGi",
                Route::Album("MPREb_K8qWMWVqXGi".into()),
            ),
            (
                "https://music.youtube.com/browse/MPRE123/",
                Route::Album("MPRE123".into()),
            ),
            (
                "https://music.youtube.com/channel/UCabc",
                Route::Artist("UCabc".into()),
            ),
            (
                "https://music.youtube.com/browse/UCabc",
                Route::Artist("UCabc".into()),
            ),
            (
                "https://music.youtube.com/browse/VLPLabc",
                Route::Playlist("PLabc".into()),
            ),
            (
                "https://music.youtube.com/browse/MPSPPLshow",
                Route::Podcast("PLshow".into()),
            ),
            (
                "https://www.youtube.com/playlist?list=OLAK5uy_x",
                Route::Playlist("OLAK5uy_x".into()),
            ),
            (
                "https://music.youtube.com/playlist/?list=PLx",
                Route::Playlist("PLx".into()),
            ),
            (
                "https://music.youtube.com/playlist?list=RDCLAK5uy_x",
                Route::Playlist("RDCLAK5uy_x".into()),
            ),
            (
                "https://music.youtube.com/browse/VLRDCLAK5uy_x",
                Route::Playlist("RDCLAK5uy_x".into()),
            ),
            (
                "https://m.youtube.com/playlist?list=PLx",
                Route::Playlist("PLx".into()),
            ),
        ] {
            assert_eq!(Link::parse(link), page(route), "{link}");
        }
        let upload_album = format!(
            "{UPLOADED_ALBUM}b_po_CICr2crg7OWpchIQSGFyYm91ciBMaWdodHMaDFRoZSBMYW50ZXJucyIDZ3BtIGRlbHV4ZQ"
        );
        let upload_artist = format!("{UPLOADED_ARTIST}a_po_x");
        for route in [
            Route::Album("MPREb_x".into()),
            Route::Album(upload_album),
            Route::Playlist("PLx".into()),
            Route::Artist("UCx".into()),
            Route::Artist(upload_artist),
        ] {
            let url = route.link().unwrap();
            assert_eq!(Link::parse(&url), page(route.clone()), "{url}");
            assert_eq!(Link::parse_web(&url), page(route), "{url}");
        }
        let too_long_upload = format!(
            "https://music.youtube.com/browse/{UPLOADED_ALBUM}{}",
            "a".repeat(MAX_UPLOAD_ID)
        );
        let bare_upload = format!("https://music.youtube.com/browse/{UPLOADED_ALBUM}");
        let bad_upload = format!("https://music.youtube.com/browse/{UPLOADED_ALBUM}bad%20id");
        for link in [
            "",
            "dQw4w9WgXcQ",
            "daft punk",
            "music.youtube.com",
            "https://music.youtube.com/watch",
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ extra",
            "https://music.youtube.com/playlist?list=RDAMVMx",
            "https://music.youtube.com/browse/VLRDAMVMx",
            "https://music.youtube.com/playlist?list=PL%22x",
            "https://music.youtube.com/playlist?list=PL%20x",
            "https://music.youtube.com/browse/VL",
            "https://music.youtube.com/browse/MPSP",
            "https://music.youtube.com/browse/FEmusic_home",
            "https://music.youtube.com/channel/abc",
            "https://music.youtube.com/browse/MPREb_a/b",
            "https://ytimg.com/watch?v=dQw4w9WgXcQ",
            "https://m.youtube.com.evil.com/playlist?list=PLx",
            too_long_upload.as_str(),
            bare_upload.as_str(),
            bad_upload.as_str(),
        ] {
            assert_eq!(Link::parse(link), None, "{link}");
        }
    }
}
