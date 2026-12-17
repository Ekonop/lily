use std::collections::HashSet;
use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};

use super::convert::{CARD_THUMB, HEADER_THUMB, join_artists, resize_thumb};
use crate::i18n::tr_noop;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Account {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub photo: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountChannel {
    pub account: Account,
    pub page: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedInAccount {
    pub id: u64,
    pub account: Option<Account>,
    pub page: Option<String>,
    pub is_active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ArtistRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
}

impl ArtistRef {
    /// Same artist by ID or case-insensitive name, since rows can omit IDs or use aliases.
    pub fn matches(&self, other: &Self) -> bool {
        (self.id.is_some() && self.id == other.id) || folded(&self.name).eq(folded(&other.name))
    }
}

/// Lowercased on the fly, so comparing never allocates.
pub(super) fn folded(text: &str) -> impl Iterator<Item = char> + '_ {
    text.chars().flat_map(char::to_lowercase)
}

/// Fields past `id` default, as pins keep tracks across versions.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Track {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artists: Vec<ArtistRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumb: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_nr: Option<u16>,
    /// A music video, which may have a song version: audio only, and with
    /// Premium formats.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub video: bool,
    /// A file the account uploaded, which only it can play. Saved only when
    /// set, so files stay as they were.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub upload: bool,
    /// Marked explicit by YouTube. Saved only when set, so old files stay as they were.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub explicit: bool,
    /// A podcast episode's own; none for a song. Saved only when set, so
    /// files stay as they were.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episode: Option<Box<Episode>>,
    /// The row's own ID on its page: an own playlist's entry, a History
    /// play's removal token, or what deleting an upload takes. Never saved,
    /// as it means nothing elsewhere.
    #[serde(skip)]
    pub set_video_id: Option<String>,
    /// How the account rated it, as the row's list said. Saved only when set;
    /// this session's ratings take over from it.
    #[serde(default, skip_serializing_if = "super::Rating::is_none")]
    pub rating: super::Rating,
}

/// What only an episode has; boxed, as songs far outnumber episodes.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Episode {
    /// As YouTube words it, maybe empty.
    #[serde(default)]
    pub date: String,
    /// Its show, by its playlist ID, where the row links it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show: Option<String>,
    /// Start-of-day UTC unix timestamp parsed from `date`, for sorting a show's episodes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published: Option<i64>,
}

impl crate::queue::Spread for Track {
    // By name, as rows don't all carry the artist's id.
    fn artist(&self) -> &str {
        self.artists.first().map_or("", |a| a.name.as_str())
    }

    fn album(&self) -> &str {
        self.album_name()
    }
}

impl crate::queue::Identity for Track {
    type Id<'a> = &'a str;

    fn id(&self) -> &str {
        &self.id
    }
}

impl Track {
    pub fn artist_names(&self) -> String {
        join_artists(&self.artists)
    }

    pub fn first_artist_id(&self) -> Option<&str> {
        self.artists.iter().find_map(|a| a.id.as_deref())
    }

    /// A file on this PC, whose ID is its path; it plays only from there.
    pub fn is_local(&self) -> bool {
        std::path::Path::new(&self.id).is_absolute()
    }

    pub fn is_episode(&self) -> bool {
        self.episode.is_some()
    }

    /// An episode's show, by its playlist ID.
    pub fn show(&self) -> Option<&str> {
        self.episode.as_ref()?.show.as_deref()
    }

    /// Where Go to artist leads, by ID and whether it is a show: an
    /// episode's show first, else its linked artist.
    pub fn artist_page(&self) -> Option<(&str, bool)> {
        if self.is_episode() {
            self.show()
                .map(|show| (show, true))
                .or_else(|| self.first_artist_id().map(|id| (id, false)))
        } else {
            self.first_artist_id().map(|id| (id, false))
        }
    }

    pub fn is_by_any(&self, artists: &[ArtistRef]) -> bool {
        !artists.is_empty()
            && self
                .artists
                .iter()
                .any(|mine| artists.iter().any(|other| mine.matches(other)))
    }

    pub fn artist_route(&self) -> Option<Route> {
        self.artist_page().map(|(id, show)| match show {
            true => Route::Podcast(id.to_owned()),
            false => Route::Artist(id.to_owned()),
        })
    }

    /// Music YouTube makes a radio of: not a local file, upload or episode.
    pub fn seeds_radio(&self) -> bool {
        !self.is_local() && !self.upload && !self.is_episode()
    }

    /// The album's page on YouTube; a local file's album has none.
    pub fn album_id(&self) -> Option<&str> {
        self.album
            .as_ref()
            .filter(|_| !self.is_local())
            .map(|(id, _)| id.as_str())
    }

    /// What deleting the uploaded song takes, as its uploads row carries it.
    pub fn upload_entity(&self) -> Option<&str> {
        (self.set_video_id.as_deref()).filter(|e| self.upload && e.starts_with(UPLOADED_SONG))
    }

    pub fn album_name(&self) -> &str {
        self.album.as_ref().map_or("", |(_, name)| name.as_str())
    }

    /// The length in seconds, or zero when YouTube did not say.
    pub fn seconds(&self) -> f64 {
        self.duration.map_or(0.0, f64::from)
    }

    /// A larger rendition of the thumbnail for the player and Discord.
    pub fn large_thumb(&self) -> Option<String> {
        self.thumb
            .as_deref()
            .map(|url| resize_thumb(url, HEADER_THUMB))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CardKind {
    Album,
    Playlist,
    Artist,
    Genre,
    /// A single song, played with a radio after it.
    Song,
    /// A podcast's show, by its episodes' playlist ID.
    Podcast,
}

impl CardKind {
    pub fn as_str(self) -> &'static str {
        match self {
            CardKind::Album => "album",
            CardKind::Playlist => "playlist",
            CardKind::Artist => "artist",
            CardKind::Genre => "genre",
            CardKind::Song => "song",
            CardKind::Podcast => "podcast",
        }
    }
}

/// Fields past `kind` and `id` default, as pins keep cards across versions.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Card {
    pub kind: CardKind,
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub subtitle: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumb: Option<String>,
    // Boxed so non-song cards don't carry a full Track inline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track: Option<Box<Track>>,
}

impl Card {
    /// A card with only a title.
    pub fn bare(kind: CardKind, id: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            kind,
            id: id.into(),
            title: title.into(),
            subtitle: String::new(),
            thumb: None,
            track: None,
        }
    }

    /// A song card that plays `track`.
    pub fn song(track: &Track) -> Self {
        Self {
            kind: CardKind::Song,
            id: track.id.clone(),
            title: track.title.clone(),
            subtitle: track.artist_names(),
            thumb: (track.thumb.as_deref()).map(|url| resize_thumb(url, CARD_THUMB)),
            track: Some(Box::new(track.clone())),
        }
    }

    /// The year ending an album's subtitle, "Album • Artist • 2024" or "2024年".
    pub fn year(&self) -> Option<i32> {
        self.subtitle
            .rsplit(super::parse::DOT)
            .find_map(super::format::year)
    }

    /// A podcast show, episode card, or YouTube's built-in episode playlists.
    pub fn is_podcast(&self) -> bool {
        self.kind == CardKind::Podcast
            || self.track.as_deref().is_some_and(Track::is_episode)
            || matches!(self.id.as_str(), "SE" | "RDPN")
    }

    /// An album, playlist or artist page as a card to pin, once it has a
    /// title; the header's art, squared, so a banner gives its centre.
    pub fn pinning(route: &Route, header: &Header) -> Option<Self> {
        let (kind, id) = match route {
            Route::Album(id) => (CardKind::Album, id),
            Route::Playlist(id) => (CardKind::Playlist, id),
            Route::Podcast(id) => (CardKind::Podcast, id),
            // The artist's own ID, as Library's card names it, should the
            // route be an alias.
            Route::Artist(id) => (CardKind::Artist, header.artist_id.as_ref().unwrap_or(id)),
            // A search led by an artist, whose banner it shows.
            Route::Search(..) => (CardKind::Artist, header.artist_id.as_ref()?),
            _ => return None,
        };
        (!header.title.is_empty()).then(|| Self {
            kind,
            id: id.clone(),
            title: header.title.clone(),
            // shortcut: saved pins and Radar's releases keep the language their subtitle was
            // worded in; store the kind and count and word them when shown should that matter.
            subtitle: header.subtitle.clone(),
            thumb: (header.thumb.as_deref()).map(|url| resize_thumb(url, CARD_THUMB)),
            track: None,
        })
    }
}

/// How a click on one track of a section fills the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum QueueMode {
    /// Queue the whole section from the clicked track.
    Section,
    /// Play the track, then a radio based on it.
    Radio,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CardLayout {
    Carousel,
    Grid,
    Chips,
    /// Genre tiles in two rows that scroll sideways.
    Tiles,
    /// One large card for the best search match.
    Top,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Section {
    Tracks {
        title: String,
        tracks: Vec<Track>,
        mode: QueueMode,
        /// Album pages show track numbers instead of artwork.
        numbered: bool,
    },
    Cards {
        title: String,
        cards: Vec<Card>,
        layout: CardLayout,
    },
}

impl Section {
    pub fn title(&self) -> &str {
        match self {
            Self::Tracks { title, .. } | Self::Cards { title, .. } => title,
        }
    }

    pub fn item_count(&self) -> usize {
        match self {
            Self::Tracks { tracks, .. } => tracks.len(),
            Self::Cards { cards, .. } => cards.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.item_count() == 0
    }

    /// A card section's cards; none for tracks.
    pub fn cards(&self) -> &[Card] {
        match self {
            Self::Cards { cards, .. } => cards,
            Self::Tracks { .. } => &[],
        }
    }
}

/// Who can see an own playlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PlaylistPrivacy {
    Public,
    Unlisted,
    Private,
}

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Header {
    /// "Album", "Playlist", "Artist"…, shown above the title.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub label: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub subtitle: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub meta: String,
    /// Full artist bio or playlist/show description, trimmed and empty-free.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thumb: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub round: bool,
    /// Artists show their wide header image behind the title.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub banner: bool,
    /// Playlist whose tracks Shuffle loads when the page's are incomplete.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shuffle_playlist: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub radio_id: Option<String>,
    /// A playlist's song count, counting those not loaded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
    /// One of the account's own playlists, which it can edit.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub editable: bool,
    /// Who can see the account's own playlist.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub privacy: Option<PlaylistPrivacy>,
    /// Whether the album or playlist is in the library; unknown signed out
    /// and on the account's own playlists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved: Option<bool>,
    /// The playlist saving it targets, an album's being its audio playlist.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub save_id: Option<String>,
    /// Whether the account is subscribed to the artist; unknown signed out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscribed: Option<bool>,
    /// The channel subscribing to the artist takes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
    /// The artist's own ID, which its songs name; the route's may be an alias.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artist_id: Option<String>,
}

impl Header {
    /// The page's address, or that of the artist a search is led by.
    pub fn link(&self, route: &Route) -> Option<String> {
        route
            .link()
            .or_else(|| link("artist", self.artist_id.as_deref()?))
    }
}

#[derive(Debug, Clone, Default)]
pub struct Page {
    pub header: Option<Header>,
    pub sections: Vec<Section>,
    /// What the page still has to fetch after it shows; `Api::complete`
    /// fetches a step of it at a time.
    pub more: Option<More>,
    /// Library's albums are only part of the list (the rest still coming or
    /// failed), so ordering them would mislead.
    pub albums_cut_short: bool,
    /// Signed-in Home's mood chips; empty on every other page.
    pub chips: Vec<HomeChip>,
}

/// A Home mood chip: its label and the `params` its feed is browsed with.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HomeChip {
    pub title: String,
    pub params: String,
}

impl Page {
    /// The tracks the header's Play and Shuffle buttons queue: the page's
    /// track list, which comes first.
    pub fn header_tracks(&self) -> &[Track] {
        match self.sections.first() {
            Some(Section::Tracks { tracks, .. }) if self.header.is_some() => tracks,
            _ => &[],
        }
    }

    /// `header_tracks`, taken out of the page.
    pub fn into_header_tracks(self) -> Vec<Track> {
        match self.sections.into_iter().next() {
            Some(Section::Tracks { tracks, .. }) if self.header.is_some() => tracks,
            _ => Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum More {
    /// The rest of a long playlist's tracks.
    Tracks(MoreTracks),
    /// The home feed's further shelves.
    Shelves(super::home_feed::Feed),
    /// The shelves below Songs on All, deferred so the first results show sooner.
    SearchShelves(String),
    /// One kind of search result's rest, from this token.
    Search(String),
    /// Library's further saved albums, artists and shows: each list's kind
    /// and next token, in the order they load.
    Library(Vec<(CardKind, String)>),
    /// The rest of a page's one grid, of this kind, from this token.
    Cards(String, CardKind),
}

#[derive(Debug, Clone)]
pub struct MoreTracks {
    pub(super) token: String,
    pub(super) count: Option<u64>,
    /// Entries listed, as YouTube may resend a page from the start.
    pub(super) seen: HashSet<String>,
    /// Tokens already followed, hashed, so a list that loops back ends.
    pub(super) used: HashSet<u64>,
    /// Most songs listed: an endless mix stops, a real playlist doesn't.
    pub(super) cap: usize,
}

impl More {
    /// Whether two continuations point at the same next step.
    pub fn same_step(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Tracks(a), Self::Tracks(b)) => a.token == b.token,
            (Self::Search(a), Self::Search(b)) => a == b,
            (Self::SearchShelves(a), Self::SearchShelves(b)) => a == b,
            (Self::Cards(a, ak), Self::Cards(b, bk)) => a == b && ak == bk,
            (Self::Library(a), Self::Library(b)) => a == b,
            (Self::Shelves(_), Self::Shelves(_)) => true,
            _ => false,
        }
    }
}

impl MoreTracks {
    pub(super) fn new(token: String, count: Option<u64>, seen: HashSet<String>) -> Self {
        Self {
            token,
            count,
            seen,
            used: HashSet::new(),
            cap: usize::MAX,
        }
    }

    /// True when `later` has already followed this step's continuation token.
    pub fn followed_by(&self, later: &Self) -> bool {
        later.used.contains(&token_hash(&self.token))
    }

    #[cfg(test)]
    pub fn test_step(token: &str, followed: &[&str]) -> Self {
        Self {
            token: token.to_owned(),
            count: None,
            seen: HashSet::new(),
            used: followed.iter().map(|t| token_hash(t)).collect(),
            cap: usize::MAX,
        }
    }
}

/// Tokens kept as hashes, as each can run to hundreds of bytes.
pub(super) fn token_hash(token: &str) -> u64 {
    BuildHasherDefault::<DefaultHasher>::default().hash_one(token)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Route {
    Home,
    /// Signed-in Home through one mood chip, by the chip's `params`.
    HomeMood(String),
    Explore,
    Library,
    LibraryPlaylists,
    LibraryAlbums,
    LibraryArtists,
    LibrarySongs,
    LibraryPodcasts,
    /// A user-created playlist folder, by its local UUID.
    Folder(String),
    /// A playlist kept on this PC, by its local UUID.
    LocalPlaylist(String),
    /// The songs played: the account's YouTube Music history when signed
    /// in, otherwise the one kept locally.
    History,
    Downloads,
    /// Songs in the folders the user added.
    LocalFiles,
    /// New releases from the artists the account follows and plays, made on
    /// this PC.
    ReleaseRadar,
    /// One of the account's lists of uploads.
    Uploads(UploadList),
    /// What played most on this PC in a month, a year or ever.
    Replay(ReplayPeriod),
    /// Every kind's top results, or one kind's full list.
    Search(String, Option<SearchKind>),
    Album(String),
    Playlist(String),
    Artist(String),
    Genre(String),
    /// A podcast's show, by its episodes' playlist ID.
    Podcast(String),
}

/// Each section of the account's library that can open on its own or sort.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LibraryList {
    Playlists,
    Albums,
    Artists,
    Songs,
    Podcasts,
}

/// How a library section, playlist or album is ordered.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum LibrarySort {
    /// As YouTube lists it.
    #[default]
    Added,
    Title,
    Artist,
    Year,
    Album,
    Duration,
}

/// The orders a playlist, album or song list can list its songs in.
pub const LIST_SORTS: [LibrarySort; 5] = [
    LibrarySort::Added,
    LibrarySort::Title,
    LibrarySort::Artist,
    LibrarySort::Album,
    LibrarySort::Duration,
];

/// The orders a card grid (folders, uploaded artists) can list its cards in.
pub const CARD_SORTS: [LibrarySort; 2] = [LibrarySort::Added, LibrarySort::Title];

impl LibraryList {
    pub fn browse_id(self) -> &'static str {
        match self {
            Self::Playlists => "FEmusic_liked_playlists",
            Self::Albums => "FEmusic_liked_albums",
            Self::Artists => "FEmusic_library_corpus_artists",
            Self::Songs => "FEmusic_liked_videos",
            Self::Podcasts => "FEmusic_library_non_music_audio_list",
        }
    }

    pub fn card_kind(self) -> Option<CardKind> {
        match self {
            Self::Playlists => Some(CardKind::Playlist),
            Self::Albums => Some(CardKind::Album),
            Self::Artists => Some(CardKind::Artist),
            Self::Podcasts => Some(CardKind::Podcast),
            Self::Songs => None,
        }
    }

    /// YouTube only honours server-side A-to-Z on Albums, Artists and Songs.
    pub fn sorted_by_youtube(self, sort: LibrarySort) -> bool {
        sort == LibrarySort::Title && !matches!(self, Self::Playlists | Self::Podcasts)
    }

    pub fn token(self, sort: LibrarySort) -> String {
        super::parse::proto::library_token(
            self.browse_id(),
            self.sorted_by_youtube(sort),
            self != Self::Podcasts,
        )
    }

    pub fn sorts(self) -> &'static [LibrarySort] {
        match self {
            Self::Albums => &[
                LibrarySort::Added,
                LibrarySort::Title,
                LibrarySort::Artist,
                LibrarySort::Year,
            ],
            Self::Songs => &LIST_SORTS,
            Self::Playlists | Self::Artists | Self::Podcasts => {
                &[LibrarySort::Added, LibrarySort::Title]
            }
        }
    }

    pub fn route(self) -> Route {
        match self {
            Self::Playlists => Route::LibraryPlaylists,
            Self::Albums => Route::LibraryAlbums,
            Self::Artists => Route::LibraryArtists,
            Self::Songs => Route::LibrarySongs,
            Self::Podcasts => Route::LibraryPodcasts,
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Playlists => crate::i18n::tr!("Playlists"),
            Self::Albums => crate::i18n::tr!("Albums"),
            Self::Artists => crate::i18n::tr!("Artists"),
            Self::Songs => crate::i18n::tr!("Songs"),
            Self::Podcasts => crate::i18n::tr!("Podcasts"),
        }
    }
}

/// The account's uploads, listed by song, album or artist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UploadList {
    Songs,
    Albums,
    Artists,
}

impl UploadList {
    pub fn browse_id(self) -> &'static str {
        match self {
            Self::Songs => "FEmusic_library_privately_owned_tracks",
            Self::Albums => "FEmusic_library_privately_owned_releases",
            Self::Artists => "FEmusic_library_privately_owned_artists",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Songs => crate::i18n::tr!("Uploads"),
            Self::Albums => crate::i18n::tr!("Uploaded albums"),
            Self::Artists => crate::i18n::tr!("Uploaded artists"),
        }
    }
}

/// A month by this PC's calendar, January being 1.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct ReplayMonth {
    pub year: i32,
    pub month: u8,
}

impl From<time::Date> for ReplayMonth {
    fn from(date: time::Date) -> Self {
        Self {
            year: date.year(),
            month: u8::from(date.month()),
        }
    }
}

impl ReplayMonth {
    /// The month before, last December for a January.
    pub fn before(self) -> Self {
        match self.month {
            1 => Self {
                year: self.year - 1,
                month: 12,
            },
            m => Self {
                year: self.year,
                month: m.saturating_sub(1),
            },
        }
    }
}

// inclusive calendar-day range, normalised so from <= through
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ReplayDays {
    from: time::Date,
    through: time::Date,
}

impl ReplayDays {
    pub fn new(a: time::Date, b: time::Date) -> Self {
        Self {
            from: a.min(b),
            through: a.max(b),
        }
    }

    pub fn single(day: time::Date) -> Self {
        Self {
            from: day,
            through: day,
        }
    }

    pub fn from(self) -> time::Date {
        self.from
    }

    pub fn through(self) -> time::Date {
        self.through
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReplayPeriod {
    Month(ReplayMonth),
    Year(i32),
    AllTime,
    Days(ReplayDays),
}

impl ReplayPeriod {
    pub fn contains(self, month: ReplayMonth) -> bool {
        match self {
            Self::Month(only) => month == only,
            Self::Year(year) => month.year == year,
            Self::AllTime => true,
            Self::Days(_) => false,
        }
    }
}

/// Uploaded albums' and artists' pages, whose IDs follow these.
pub const UPLOADED_ALBUM: &str = "FEmusic_library_privately_owned_release_detail";
pub const UPLOADED_ARTIST: &str = "FEmusic_library_privately_owned_artist_detail";
/// What deleting an uploaded song takes starts so; an album's differs.
pub const UPLOADED_SONG: &str = "t_po_";

/// An uploads list's or an uploaded album's or artist's page.
pub fn is_upload_page(id: &str) -> bool {
    id.starts_with("FEmusic_library_privately_owned_")
}

/// One kind of search result, in the order of the search page's filters
/// after All.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SearchKind {
    Songs,
    Videos,
    Artists,
    Albums,
    Playlists,
    Podcasts,
    Episodes,
    /// The account's own matches, grouped as YouTube shelves them.
    Library,
    Uploads,
}

impl SearchKind {
    /// Each kind in its declared order, by its label.
    const ALL: [(Self, &'static str); 9] = [
        (Self::Songs, tr_noop!("Songs")),
        (Self::Videos, tr_noop!("Videos")),
        (Self::Artists, tr_noop!("Artists")),
        (Self::Albums, tr_noop!("Albums")),
        (Self::Playlists, tr_noop!("Playlists")),
        (Self::Podcasts, tr_noop!("Podcasts")),
        (Self::Episodes, tr_noop!("Episodes")),
        (Self::Library, tr_noop!("Library")),
        (Self::Uploads, tr_noop!("Uploads")),
    ];

    /// Podcasts unless hidden, and the account's own only signed in.
    pub fn offered(self, hides_podcasts: bool, signed_in: bool) -> bool {
        match self {
            Self::Podcasts | Self::Episodes => !hides_podcasts,
            Self::Library | Self::Uploads => signed_in,
            _ => true,
        }
    }

    /// The search page's filters as offered: All, then each kind.
    fn filters(
        hides_podcasts: bool,
        signed_in: bool,
    ) -> impl Iterator<Item = (Option<Self>, &'static str)> {
        let all = std::iter::once((None, tr_noop!("All")));
        let kinds = (Self::ALL.into_iter())
            .filter(move |(kind, _)| kind.offered(hides_podcasts, signed_in))
            .map(|(kind, label)| (Some(kind), label));
        all.chain(kinds)
    }

    pub fn filter_labels(
        hides_podcasts: bool,
        signed_in: bool,
    ) -> impl Iterator<Item = &'static str> {
        Self::filters(hides_podcasts, signed_in).map(|(_, label)| crate::i18n::text(label))
    }

    /// What the filter at `index` shows, `Some(None)` being All; none past the end.
    pub fn from_filter(index: i32, hides_podcasts: bool, signed_in: bool) -> Option<Option<Self>> {
        let i = usize::try_from(index).ok()?;
        Self::filters(hides_podcasts, signed_in)
            .nth(i)
            .map(|(kind, _)| kind)
    }

    /// The filter showing `kind`, All should it not be offered.
    pub fn filter(kind: Option<Self>, hides_podcasts: bool, signed_in: bool) -> i32 {
        (Self::filters(hides_podcasts, signed_in).position(|(k, _)| k == kind))
            .map_or(0, |i| i as i32)
    }

    /// Songs, videos and episodes list as songs; the rest as cards.
    pub fn songs(self) -> bool {
        matches!(self, Self::Songs | Self::Videos | Self::Episodes)
    }

    /// The account's own, mixing songs and cards in shelves.
    pub fn scoped(self) -> bool {
        matches!(self, Self::Library | Self::Uploads)
    }
}

/// A song's, album's, playlist's or artist's address on YouTube Music, by
/// the kind names cards use.
pub fn link(kind: &str, id: &str) -> Option<String> {
    let path = match kind {
        "song" => "watch?v=",
        // Albums go by their MPREb_ browse ID.
        "album" => "browse/",
        // A show shares as its episodes' playlist, as YouTube Music does.
        "playlist" | "podcast" => "playlist?list=",
        // An uploaded artist has no channel.
        "artist" if is_upload_page(id) => "browse/",
        "artist" => "channel/",
        _ => return None,
    };
    Some(format!("https://music.youtube.com/{path}{id}"))
}

impl Route {
    /// The page's address on YouTube Music, for those that have one.
    pub fn link(&self) -> Option<String> {
        match self {
            Route::Album(id) => link("album", id),
            Route::Playlist(id) => link("playlist", id),
            Route::Artist(id) => link("artist", id),
            Route::Podcast(id) => link("podcast", id),
            _ => None,
        }
    }

    /// One of the account's uploads lists, or an uploaded album's or artist's page.
    pub fn is_upload(&self) -> bool {
        match self {
            Route::Uploads(_) => true,
            Route::Album(id) | Route::Artist(id) => is_upload_page(id),
            _ => false,
        }
    }

    /// What deleting the uploaded album on this page takes: its ID less the prefix.
    pub fn upload_entity(&self) -> Option<&str> {
        match self {
            Route::Album(id) => id.strip_prefix(UPLOADED_ALBUM),
            _ => None,
        }
    }

    /// Long paged lists whose continuation batches wait until the user scrolls near the end.
    pub fn pages_on_scroll(&self) -> bool {
        matches!(
            self,
            Route::Playlist(_)
                | Route::LibrarySongs
                | Route::Podcast(_)
                | Route::Search(_, Some(_))
        )
    }

    // pages where ctrl+shift+f narrows the loaded tracks and cards in place
    pub fn searches_rows(&self) -> bool {
        matches!(
            self,
            Route::Library
                | Route::LibraryPlaylists
                | Route::LibraryAlbums
                | Route::LibraryArtists
                | Route::LibrarySongs
                | Route::LibraryPodcasts
                | Route::History
                | Route::Downloads
                | Route::LocalFiles
                | Route::Folder(_)
                | Route::LocalPlaylist(_)
                | Route::Playlist(_)
                | Route::Uploads(_)
                | Route::Album(_)
        )
    }

    /// Home itself or one of its mood chips.
    pub fn is_home(&self) -> bool {
        matches!(self, Route::Home | Route::HomeMood(_))
    }

    pub fn nav_name(&self) -> &'static str {
        match self {
            Route::Home | Route::HomeMood(_) => "home",
            Route::Explore => "explore",
            Route::Library => "library",
            Route::History => "history",
            Route::Downloads => "downloads",
            Route::LocalFiles => "local",
            _ => "",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_name_each_kind_and_skip_pages_without_one() {
        assert_eq!(
            link("song", "dQw4w9WgXcQ").as_deref(),
            Some("https://music.youtube.com/watch?v=dQw4w9WgXcQ")
        );
        assert_eq!(
            Route::Album("MPREb_x".into()).link().as_deref(),
            Some("https://music.youtube.com/browse/MPREb_x")
        );
        assert_eq!(
            Route::Playlist("PLx".into()).link().as_deref(),
            Some("https://music.youtube.com/playlist?list=PLx")
        );
        assert_eq!(
            Route::Artist("UCx".into()).link().as_deref(),
            Some("https://music.youtube.com/channel/UCx")
        );
        let uploaded = format!("{UPLOADED_ARTIST}a_po_x");
        assert_eq!(
            Route::Artist(uploaded.clone()).link(),
            Some(format!("https://music.youtube.com/browse/{uploaded}")),
            "an uploaded artist has no channel"
        );
        assert_eq!(
            Route::Podcast("PLshow".into()).link().as_deref(),
            Some("https://music.youtube.com/playlist?list=PLshow"),
            "a show as its episodes' playlist"
        );
        assert_eq!(link("genre", "x"), None);
        assert_eq!(Route::Home.link(), None);
        assert_eq!(Route::Search("x".into(), None).link(), None);
        assert_eq!(
            Route::Search("x".into(), Some(SearchKind::Songs)).link(),
            None
        );
    }

    #[test]
    fn pages_pin_as_cards() {
        let mut header = Header {
            title: "Currents".into(),
            subtitle: "Tame Impala".into(),
            thumb: Some("https://lh3.googleusercontent.com/a=w1440-h600-p-l90-rj".into()),
            ..Default::default()
        };
        let album = Card::pinning(&Route::Album("MPREb1".into()), &header).unwrap();
        assert_eq!((album.kind, album.id.as_str()), (CardKind::Album, "MPREb1"));
        assert_eq!(
            album.thumb.as_deref(),
            Some("https://lh3.googleusercontent.com/a=w240-h240-p-l80-rj"),
            "square, at the card's size with smart crop preserved"
        );
        let show = Card::pinning(&Route::Podcast("PLshow".into()), &header).unwrap();
        assert_eq!((show.kind, show.id.as_str()), (CardKind::Podcast, "PLshow"));
        let artist = Route::Artist("UC1".into());
        assert_eq!(Card::pinning(&artist, &header).unwrap().id, "UC1");
        header.artist_id = Some("UC2".into());
        assert_eq!(
            Card::pinning(&artist, &header).unwrap().id,
            "UC2",
            "by its own ID, not an alias"
        );
        let search = Route::Search("x".into(), None);
        let led = Card::pinning(&search, &header).unwrap();
        assert_eq!((led.kind, led.id.as_str()), (CardKind::Artist, "UC2"));
        assert_eq!(
            header.link(&search).as_deref(),
            Some("https://music.youtube.com/channel/UC2"),
            "a search's top artist"
        );
        assert_eq!(header.link(&artist).as_deref(), artist.link().as_deref());
        assert_eq!(Card::pinning(&Route::Library, &header), None);
        header.title.clear();
        assert_eq!(
            Card::pinning(&Route::Playlist("PL1".into()), &header),
            None,
            "not loaded yet"
        );
    }

    #[test]
    fn tracks_read_without_their_other_fields_but_never_without_an_id() {
        let track: Track = serde_json::from_str(r#"{"id": "v1"}"#).unwrap();
        assert_eq!(
            track,
            Track {
                id: "v1".into(),
                ..Default::default()
            }
        );
        assert!(serde_json::from_str::<Track>("{}").is_err());
    }

    #[test]
    fn uploads_are_known_by_route_and_saved_only_when_set() {
        let album = Route::Album(format!("{UPLOADED_ALBUM}b_po_y"));
        assert!(album.is_upload() && Route::Uploads(UploadList::Songs).is_upload());
        assert_eq!(album.upload_entity(), Some("b_po_y"));
        assert!(!Route::Album("MPREb_x".into()).is_upload());
        assert_eq!(Route::Album("MPREb_x".into()).upload_entity(), None);

        let mut track = Track {
            id: "v1".into(),
            upload: true,
            set_video_id: Some("t_po_one".into()),
            ..Default::default()
        };
        assert_eq!(track.upload_entity(), Some("t_po_one"));
        let saved = serde_json::to_string(&track).unwrap();
        assert!(serde_json::from_str::<Track>(&saved).unwrap().upload);
        track.set_video_id = Some("playlist entry".into());
        assert_eq!(track.upload_entity(), None, "an own playlist's entry");
        track.upload = false;
        let saved = serde_json::to_string(&track).unwrap();
        assert!(!saved.contains("upload"), "files stay as they were");
        assert!(!saved.contains("episode"));
        assert!(!saved.contains("rating"));
        track.rating = crate::api::Rating::Like;
        let saved = serde_json::to_string(&track).unwrap();
        assert_eq!(
            serde_json::from_str::<Track>(&saved).unwrap().rating,
            track.rating
        );
    }

    #[test]
    fn episodes_keep_their_mark_and_show_and_seed_no_radio() {
        let episode = Track {
            id: "e".into(),
            episode: Some(Box::new(Episode {
                date: String::new(),
                show: Some("PLshow".into()),
                published: Some(1_731_801_600),
            })),
            ..Default::default()
        };
        let again: Track = serde_json::from_str(&serde_json::to_string(&episode).unwrap()).unwrap();
        assert!(again.is_episode() && again.show() == Some("PLshow"));
        assert_eq!(
            again.episode.as_ref().and_then(|e| e.published),
            Some(1_731_801_600)
        );
        let older: Track = serde_json::from_str(r#"{"id": "e", "episode": {}}"#).unwrap();
        assert!(older.is_episode() && older.show().is_none(), "no show");
        assert_eq!(older.episode.as_ref().and_then(|e| e.published), None);
        assert!(!episode.seeds_radio());
        let song = Track {
            id: "s".into(),
            ..Default::default()
        };
        assert!(song.seeds_radio() && !song.is_episode());
        let upload = Track {
            upload: true,
            ..song
        };
        assert!(!upload.seeds_radio(), "YouTube makes no radio of an upload");
    }

    #[test]
    fn search_filters_map_to_kinds_and_back() {
        for (hides, signed_in, count) in [(false, true, 10), (false, false, 8), (true, true, 8)] {
            assert_eq!(SearchKind::from_filter(0, hides, signed_in), Some(None));
            assert_eq!(SearchKind::filter(None, hides, signed_in), 0);
            assert_eq!(SearchKind::filter_labels(hides, signed_in).count(), count);
            for i in 1..count as i32 {
                let kind = SearchKind::from_filter(i, hides, signed_in).unwrap();
                assert!(kind.is_some_and(|k| k.offered(hides, signed_in)));
                assert_eq!(SearchKind::filter(kind, hides, signed_in), i);
            }
            assert_eq!(
                SearchKind::from_filter(count as i32, hides, signed_in),
                None
            );
            assert_eq!(SearchKind::from_filter(-1, hides, signed_in), None);
        }
        let library = Some(SearchKind::Library);
        assert_eq!(
            SearchKind::filter(library, true, true),
            6,
            "past the hidden podcasts"
        );
        assert_eq!(
            SearchKind::filter(library, false, false),
            0,
            "signed out, All"
        );
    }

    #[test]
    fn scroll_paged_routes_cover_playlists_library_songs_podcasts_and_filtered_search() {
        let search = |kind| Route::Search("x".into(), kind);
        assert!(search(Some(SearchKind::Songs)).pages_on_scroll());
        assert!(search(Some(SearchKind::Videos)).pages_on_scroll());
        assert!(search(Some(SearchKind::Albums)).pages_on_scroll());
        assert!(Route::Playlist("PLx".into()).pages_on_scroll());
        assert!(Route::LibrarySongs.pages_on_scroll());
        assert!(Route::Podcast("MPSPx".into()).pages_on_scroll());
        assert!(!search(None).pages_on_scroll());
        assert!(!Route::Album("MPREb_x".into()).pages_on_scroll());
        assert!(!Route::Home.pages_on_scroll());
        assert!(!Route::Library.pages_on_scroll());
    }

    #[test]
    fn explicit_flag_skips_false_and_card_helpers_work() {
        let clean = Track {
            id: "a".into(),
            ..Default::default()
        };
        assert!(!serde_json::to_string(&clean).unwrap().contains("explicit"));
        let dirty = Track {
            id: "b".into(),
            explicit: true,
            ..Default::default()
        };
        let round: Track = serde_json::from_str(&serde_json::to_string(&dirty).unwrap()).unwrap();
        assert!(round.explicit);

        let mut card = Card::bare(CardKind::Album, "MPRE1", "LP");
        card.subtitle = "アルバム • Artist • 2024年".into();
        assert_eq!(card.year(), Some(2024));
        assert!(!card.is_podcast());
        assert!(Card::bare(CardKind::Playlist, "RDPN", "New episodes").is_podcast());
        assert!(Card::bare(CardKind::Playlist, "SE", "Episodes for later").is_podcast());
        assert!(Card::bare(CardKind::Podcast, "PLshow", "Show").is_podcast());

        let t = Track {
            id: "x".into(),
            artists: vec![ArtistRef {
                id: Some("UC1".into()),
                name: "Radiohead".into(),
            }],
            ..Default::default()
        };
        assert!(t.is_by_any(&[ArtistRef {
            id: None,
            name: "radiohead".into()
        }]));
        assert!(t.is_by_any(&[ArtistRef {
            id: Some("UC1".into()),
            name: "Alias".into()
        }]));
        assert!(!t.is_by_any(&[ArtistRef {
            id: Some("UC2".into()),
            name: "Other".into()
        }]));
        assert!(!t.is_by_any(&[]));
    }

    #[test]
    fn account_omits_empty_optional_fields_in_json() {
        let minimal = Account {
            name: "Alex".into(),
            handle: None,
            photo: None,
        };
        let raw = serde_json::to_string(&minimal).unwrap();
        assert!(!raw.contains("handle") && !raw.contains("photo"));
        assert_eq!(serde_json::from_str::<Account>(&raw).unwrap(), minimal);

        let track = Track {
            id: "v1".into(),
            title: "Song".into(),
            artists: vec![ArtistRef {
                id: None,
                name: "Artist".into(),
            }],
            ..Default::default()
        };
        let track_json = serde_json::to_string(&track).unwrap();
        for omitted in [
            "\"id\":null",
            "album",
            "duration",
            "thumb",
            "track_nr",
            "video",
        ] {
            assert!(!track_json.contains(omitted), "{omitted} in {track_json}");
        }
        assert_eq!(serde_json::from_str::<Track>(&track_json).unwrap(), track);

        let card = Card::bare(CardKind::Album, "MPREb_1", "LP");
        let card_json = serde_json::to_string(&card).unwrap();
        for omitted in ["subtitle", "thumb", "track"] {
            assert!(!card_json.contains(omitted), "{omitted} in {card_json}");
        }
        assert_eq!(serde_json::from_str::<Card>(&card_json).unwrap(), card);

        let header = Header {
            title: "LP".into(),
            saved: Some(false),
            ..Default::default()
        };
        let header_json = serde_json::to_string(&header).unwrap();
        for omitted in [
            "label",
            "subtitle",
            "meta",
            "description",
            "thumb",
            "round",
            "banner",
            "editable",
            "privacy",
            "subscribed",
        ] {
            assert!(!header_json.contains(omitted), "{omitted} in {header_json}");
        }
        assert_eq!(
            serde_json::from_str::<Header>(&header_json).unwrap(),
            header
        );
    }

    #[test]
    fn replay_days_normalises_order_and_never_matches_whole_months() {
        let oct31 = time::Date::from_calendar_date(2026, time::Month::October, 31).unwrap();
        let nov01 = time::Date::from_calendar_date(2026, time::Month::November, 1).unwrap();
        let forward = ReplayDays::new(oct31, nov01);
        let reversed = ReplayDays::new(nov01, oct31);
        assert_eq!(forward, reversed);
        assert_eq!(forward.from(), oct31);
        assert_eq!(forward.through(), nov01);

        let one = ReplayDays::single(nov01);
        assert_eq!((one.from(), one.through()), (nov01, nov01));

        let oct = ReplayMonth {
            year: 2026,
            month: 10,
        };
        let nov = ReplayMonth {
            year: 2026,
            month: 11,
        };
        assert!(!ReplayPeriod::Days(forward).contains(oct));
        assert!(!ReplayPeriod::Days(forward).contains(nov));
        assert!(ReplayPeriod::Month(nov).contains(nov));
        assert!(!ReplayPeriod::Month(nov).contains(oct));
        assert!(ReplayPeriod::Year(2026).contains(nov));
        assert!(ReplayPeriod::AllTime.contains(oct));
    }

    #[test]
    fn route_searches_rows_matches_searchable_pages_and_track_identity() {
        use crate::queue::Identity;

        let track = Track {
            id: "v1".into(),
            ..Default::default()
        };
        assert_eq!(track.id(), "v1");

        let searchable = [
            Route::Library,
            Route::LibraryPlaylists,
            Route::LibraryAlbums,
            Route::LibraryArtists,
            Route::LibrarySongs,
            Route::LibraryPodcasts,
            Route::History,
            Route::Downloads,
            Route::LocalFiles,
            Route::Folder("f1".into()),
            Route::LocalPlaylist("lp1".into()),
            Route::Playlist("PL1".into()),
            Route::Uploads(UploadList::Songs),
            Route::Uploads(UploadList::Albums),
            Route::Uploads(UploadList::Artists),
            Route::Album("MPREb_1".into()),
        ];
        for route in &searchable {
            assert!(route.searches_rows(), "{route:?} should search rows");
        }

        let not_searchable = [
            Route::Home,
            Route::HomeMood("chill".into()),
            Route::Explore,
            Route::ReleaseRadar,
            Route::Replay(ReplayPeriod::AllTime),
            Route::Search("x".into(), None),
            Route::Search("x".into(), Some(SearchKind::Songs)),
            Route::Artist("UC1".into()),
            Route::Genre("g1".into()),
            Route::Podcast("PLshow".into()),
        ];
        for route in &not_searchable {
            assert!(!route.searches_rows(), "{route:?} should not search rows");
        }
    }

    #[test]
    fn library_song_sorts_card_sorts_item_count_and_continuation_tracking() {
        use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};

        assert_eq!(
            LibraryList::Songs.sorts(),
            &[
                LibrarySort::Added,
                LibrarySort::Title,
                LibrarySort::Artist,
                LibrarySort::Album,
                LibrarySort::Duration,
            ]
        );
        assert_eq!(CARD_SORTS, [LibrarySort::Added, LibrarySort::Title]);

        let tracks = Section::Tracks {
            title: String::new(),
            tracks: vec![Track::default(), Track::default()],
            mode: QueueMode::Section,
            numbered: false,
        };
        assert_eq!(tracks.item_count(), 2);
        assert!(!tracks.is_empty());

        let empty_cards = Section::Cards {
            title: String::new(),
            cards: Vec::new(),
            layout: CardLayout::Grid,
        };
        assert_eq!(empty_cards.item_count(), 0);
        assert!(empty_cards.is_empty());

        let first = MoreTracks::new("tok_1".into(), None, HashSet::new());
        let mut later = MoreTracks::new("tok_2".into(), None, HashSet::new());
        assert!(!first.followed_by(&later));
        later
            .used
            .insert(BuildHasherDefault::<DefaultHasher>::default().hash_one("tok_1"));
        assert!(first.followed_by(&later));
        assert!(More::Tracks(first.clone()).same_step(&More::Tracks(first)));
        assert!(More::SearchShelves("jazz".into()).same_step(&More::SearchShelves("jazz".into())));
    }
}
