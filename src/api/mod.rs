mod account;
pub(crate) mod cache;
mod convert;
pub mod export;
mod format;
mod history;
mod home_feed;
pub mod import;
mod innertube;
mod library;
pub mod listening_history;
pub mod lyrics;
mod model;
mod pages;
mod parse;
mod upload_file;

use lyrics::matching::Recording;
use std::sync::{Arc, Mutex, PoisonError};

pub(crate) use convert::is_fife_rewritable;
pub use convert::{
    ARTWORK_TIERS, CARD_THUMB, album_artist, allowed_portrait, canonical_key, cropped,
    resize_thumb, snap_artwork_tier, sort_key,
};
#[cfg(test)]
pub use convert::{CARD_TIER, PLAYER_TIER, SMALL_TIER};
pub use format::{format_duration, playlist_meta, plays, recount_songs, songs};
pub use history::{Watched, Watchtime, forget_tracking, keep_tracking};
pub use home_feed::{LISTEN_AGAIN, add_recent, arrange as arrange_home, shelf_title};
pub(crate) use innertube::{CREATOR, Client, REMIX};
pub use innertube::{ContentLocale, prune_cookies};
pub use library::{PlaylistOption, Rating, SongLibrary};
pub use lyrics::{Lyrics, with_known_duration};
pub use model::*;
pub use pages::{Chapter, Credit, Markers, Replays, chapter_at, no_results};
pub use parse::locale::AlbumType;
pub(crate) use upload_file::{check_upload_size, check_upload_type};

/// Most songs listed of an endless mix, or of a search's songs.
pub const PLAYLIST_LIMIT: usize = 500;
/// Songs a long playlist's next step loads, as its rows near the end.
const PLAYLIST_STEP: usize = 500;
/// Most songs in a Home song shelf: five columns.
const SHELF_SONGS: usize = 20;
const VIDEO_ID_LEN: usize = 11;

pub type Result<T> = std::result::Result<T, String>;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// Requests carrying the sign-in, or an error without one, for what is the account's alone.
fn signed_in(q: &innertube::Query) -> Result<innertube::Query> {
    let q = q.clone().signed_in();
    if q.is_signed_in() {
        Ok(q)
    } else {
        Err("not signed in".into())
    }
}

/// `body`, unless answered signed out, so neither changed nor read the account.
fn of_account(body: String) -> Result<String> {
    if innertube::answered_signed_out(&body) {
        Err("signed out".into())
    } else {
        Ok(body)
    }
}

/// Whether `id` holds only the characters of YouTube's IDs.
pub fn id_chars(id: &str) -> bool {
    id.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Whether `id` is a YouTube video's, as a local file's path never is.
pub fn is_video_id(id: &str) -> bool {
    id.len() == VIDEO_ID_LEN && id_chars(id)
}

/// `id`, should it be a video's. Every call that sends a track's ID to
/// YouTube takes it through here, so a local file's path never leaves.
fn video_id(id: &str) -> Result<&str> {
    if is_video_id(id) {
        Ok(id)
    } else {
        Err("not a YouTube song".into())
    }
}

/// Only the same recording by one of the same artists counts, never an edit or
/// a namesake; labels such as "(Official Video)" and a video's leading artist don't.
fn is_song_version(video: &Track, recording: &Recording, song: &Track) -> bool {
    song.is_by_any(&video.artists) && recording.same_as(&Recording::new(song))
}

type CachedGenres = Option<(ContentLocale, Arc<Vec<pages::Genre>>)>;

#[derive(Clone)]
pub struct Api {
    tube: innertube::InnerTube,
    /// Moods & genres, cached per resolved locale for the session.
    genres: Arc<Mutex<CachedGenres>>,
    /// 7-day locale-keyed disk cache for moods & genres.
    moods: Arc<pages::MoodsCache>,
    /// Eagerly started Home continuation batches, cleared on account or locale change.
    home_prefetch: Arc<home_feed::HomePrefetch>,
    /// Session LRU caches and in-flight request coalescing.
    cache: Arc<cache::ApiCache>,
    /// Signs in as one account, whichever signs in later; none follows the store.
    pin: Option<innertube::Pin>,
}

impl Api {
    pub fn new() -> Self {
        innertube::seed_version(crate::settings::load_client_version());
        Self::in_dir(
            &crate::settings::data_dir(),
            crate::settings::load_visitor(),
        )
    }

    /// A client keeping its sign-in in `dir`.
    pub(crate) fn in_dir(dir: &std::path::Path, visitor: Option<String>) -> Self {
        let tube = innertube::InnerTube::new(dir);
        if let Some(id) = visitor {
            tube.seed_visitor(id);
        }
        Self {
            tube,
            genres: Default::default(),
            moods: Arc::new(pages::MoodsCache::new(dir.join("moods"))),
            home_prefetch: Arc::new(home_feed::HomePrefetch::new()),
            cache: Arc::new(cache::ApiCache::new()),
            pin: None,
        }
    }

    /// A copy that keeps the account signed in now, or a pinned copy's own
    /// with its renewed cookies, for edits that must finish where they began.
    pub fn pinned(&self) -> Self {
        Self {
            pin: Some(self.tube.pin(self.pin.as_ref())),
            ..self.clone()
        }
    }

    /// Updates Music language & region, clearing in-flight Home batches and session caches.
    pub fn set_content_locale(&self, locale: ContentLocale) {
        self.tube.set_locale(locale);
        self.home_prefetch.clear();
        self.cache.clear();
        *self.genres.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    // Trims cold session caches and shrinks memory when the app is idle.
    pub fn trim_caches(&self) {
        self.cache.trim_idle();
        lyrics::trim_caches();
    }

    /// Requests sent signed out.
    fn query(&self) -> innertube::Query {
        self.tube.query().signing_in_as(self.pin.clone())
    }

    /// Requests sending the sign-in cookie, should there be one.
    fn user_query(&self) -> innertube::Query {
        self.query().signed_in()
    }

    /// A YouTube visitor ID, which the player endpoint wants.
    pub async fn visitor_data(
        &self,
        fresh: bool,
    ) -> std::result::Result<String, crate::http::FetchError> {
        self.tube.visitor(fresh).await.map_err(Into::into)
    }

    /// Drops a visitor ID YouTube refused, so later songs don't send it, nor
    /// Home batches already asked with it linger.
    pub fn forget_visitor(&self, visitor: &str) {
        self.tube.forget_visitor(visitor);
        self.home_prefetch.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: &str, title: &str, artists: &[(&str, &str)]) -> Track {
        Track {
            id: id.into(),
            title: title.into(),
            artists: artists
                .iter()
                .map(|(id, name)| ArtistRef {
                    id: (!id.is_empty()).then(|| (*id).into()),
                    name: (*name).into(),
                })
                .collect(),
            ..Default::default()
        }
    }

    fn swaps(video: &Track, song: &Track) -> bool {
        is_song_version(video, &Recording::new(video), song)
    }

    #[test]
    fn matches_a_music_video_to_its_song() {
        let video = track(
            "mqEZcXdtAUA",
            "Fever",
            &[("UCbuck", "Buckshot"), ("UCfake", "fakemink")],
        );
        let song = track(
            "FDzYuXpyUTI",
            "Fever",
            &[("UCbuck", "Buckshot"), ("UCfake", "fakemink")],
        );
        assert!(swaps(&video, &song));
        let by_name = track("x", "fever ", &[("", "FAKEMINK")]);
        assert!(swaps(&video, &by_name));
    }

    #[test]
    fn keeps_edits_and_namesakes() {
        let video = track("mqEZcXdtAUA", "Fever", &[("UCbuck", "Buckshot")]);
        let solo = track("f61jlvSDYRc", "Fever (Solo)", &[("UCbuck", "Buckshot")]);
        assert!(!swaps(&video, &solo));
        let namesake = track("x", "Fever", &[("UCpeggy", "Peggy Lee")]);
        assert!(!swaps(&video, &namesake));

        let upload = track(
            "STX02ldQjJ4",
            "Cult Member - U Weren't Here I Really Miss You (ORIGINAL SONG + BEST PART + SLOWED)",
            &[("UCupload", "some uploader")],
        );
        let original = track(
            "x",
            "U Weren't Here I Really Miss You",
            &[("UCcult", "Cult Member")],
        );
        assert!(!swaps(&upload, &original));
    }

    fn video(title: &str) -> Track {
        Track {
            video: true,
            ..track("v", title, &[("UCart", "Artist")])
        }
    }

    fn song(title: &str) -> Track {
        track("s", title, &[("UCart", "Artist")])
    }

    /// A song listing the artists the videos below feature.
    fn featured(title: &str) -> Track {
        let artists = [("UCart", "Artist"), ("", "X"), ("", "Jay-Z")];
        track("s", title, &artists)
    }

    #[test]
    fn drops_a_videos_labels_and_leading_artist() {
        for title in [
            "Artist - Song (Official Video)",
            "Artist - Song (Official Audio)",
            "Song (Lyric Video)",
            "Song [HD]",
        ] {
            assert!(swaps(&video(title), &song("Song")), "{title}");
        }
    }

    #[test]
    fn keeps_versions_apart() {
        for title in [
            "Song (Live)",
            "Song (Remix)",
            "Song (Slowed)",
            "Song (Acoustic)",
            "Song (Remastered 2011)",
            "Song - Remastered",
            "Song ft. X - Live",
            "Song ft. X - Remastered",
            "Artist - Song (Live)",
        ] {
            assert!(!swaps(&video(title), &featured("Song")), "{title}");
        }
        assert!(swaps(&video("Song (Live)"), &song("Song (Live)")));
        assert!(!swaps(
            &video("Artist - Song (Slowed) (Visualizer)"),
            &song("Song (Sped Up)")
        ));
    }

    #[test]
    fn keeps_what_follows_a_bare_credit() {
        for tail in [
            "Stripped",
            "Lofi",
            "Reverb",
            "8D Audio",
            "Bass Boosted",
            "Part II",
        ] {
            let title = format!("Song ft. X - {tail}");
            assert!(!swaps(&video(&title), &featured("Song")), "{title}");
        }
        for title in [
            "Song ft. X (Official Video) Stripped",
            "Song ft. X -Stripped",
        ] {
            assert!(!swaps(&video(title), &featured("Song")), "{title}");
        }
        assert!(swaps(
            &video("Song ft. X - Stripped"),
            &song("Song ft. X - Stripped")
        ));
        for title in [
            "Artist - Song ft. X (Official Video)",
            "Song (feat. X)",
            "Song ft. Jay-Z",
            "Song ft. X - Official Video",
            "Song ft. X",
        ] {
            assert!(swaps(&video(title), &featured("Song")), "{title}");
        }
    }

    #[test]
    fn keeps_credited_artists_to_the_same_recording() {
        let solo = Track {
            video: true,
            ..track(
                "v",
                "Ed Sheeran - Bad Habits [Official Video]",
                &[("UCed", "Ed Sheeran")],
            )
        };
        let duet = track(
            "s",
            "Bad Habits (feat. Bring Me The Horizon)",
            &[("UCed", "Ed Sheeran"), ("UCbmth", "Bring Me The Horizon")],
        );
        assert!(!swaps(&solo, &duet), "a feature the video lacks");
        assert!(
            !swaps(&video("Song (feat. Y)"), &featured("Song")),
            "a feature the song lacks"
        );
        assert!(!swaps(&video("Song (With Strings)"), &song("Song")));
        assert!(!swaps(&video("Song"), &song("Song (With Strings)")));
        assert!(swaps(
            &video("Song (With Strings)"),
            &song("Song (With Strings)")
        ));
        assert!(swaps(&video("Song (with X)"), &featured("Song")));
        assert!(swaps(&video("Song (with Lyrics)"), &song("Song")));
    }
}
