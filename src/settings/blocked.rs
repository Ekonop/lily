//! Artists whose songs play only when chosen, kept for every account on this
//! PC and never sent to YouTube.

use std::{
    collections::{HashSet, VecDeque},
    sync::Arc,
};

use serde::{Deserialize, Serialize};

use crate::api::{ArtistRef, Card, CardKind, Track};

/// Drops tracks matching `drop` except the one at `chosen`, returning its new index.
pub fn leave_out_matching(
    tracks: &mut Vec<Track>,
    chosen: Option<usize>,
    drop: impl Fn(&Track) -> bool,
) -> Option<usize> {
    let (mut at, mut kept, mut index) = (0, 0, None);
    tracks.retain(|track| {
        let spared = Some(at) == chosen;
        let keep = spared || !drop(track);
        if spared {
            index = Some(kept);
        }
        kept += usize::from(keep);
        at += 1;
        keep
    });
    index
}

/// Saved as the list alone, oldest first; the sets are made from it, so
/// checking a song is a lookup per artist.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Blocked {
    artists: Vec<ArtistRef>,
    ids: HashSet<String>,
    /// Names by `name_key`, as some rows carry no ID and others an alias's.
    names: HashSet<u64>,
    /// Held only while Block AI music is on, never saved; shared so copies stay cheap.
    ai: Option<Arc<AiHold>>,
}

/// What Block AI music leaves out this run beyond the user's own blocks.
#[derive(Debug, Clone, Default, PartialEq)]
struct AiHold {
    listed: Option<Listed>,
    /// A copy of the spared artists, whom the list and YouTube's label both let through.
    spared: Blocked,
    /// Songs YouTube labels AI, by ID.
    tagged: HashSet<String>,
}

#[derive(Debug, PartialEq)]
struct ListedInner {
    keys: Box<[u64]>,
    /// Prefix offsets by top byte `(key >> 56) as usize`, narrowing binary search to ~N/256 keys.
    buckets: [u32; 257],
}

/// Artists named on a list, by `name_key` alone, sorted with a 256-bucket prefix index.
/// Two names sharing a 64-bit hash is a risk accepted.
#[derive(Debug, Clone, PartialEq)]
pub struct Listed(Arc<ListedInner>);

// Collects hashed artist names straight into a sorted `Listed` without staging strings.
#[derive(Default)]
pub struct ListedBuilder(Vec<u64>);

impl ListedBuilder {
    pub fn push(&mut self, name: &str) {
        self.0.push(name_key(name));
    }

    pub fn finish(mut self) -> Listed {
        self.0.sort_unstable();
        self.0.dedup();
        let mut buckets = [0u32; 257];
        for &key in &self.0 {
            buckets[(key >> 56) as usize + 1] += 1;
        }
        for i in 1..257 {
            buckets[i] += buckets[i - 1];
        }
        Listed(Arc::new(ListedInner {
            keys: self.0.into_boxed_slice(),
            buckets,
        }))
    }
}

impl<'a> FromIterator<&'a str> for Listed {
    fn from_iter<I: IntoIterator<Item = &'a str>>(names: I) -> Self {
        let mut builder = Self::builder();
        for name in names {
            builder.push(name);
        }
        builder.finish()
    }
}

impl Listed {
    pub fn builder() -> ListedBuilder {
        ListedBuilder::default()
    }

    pub fn builder_with_capacity(cap: usize) -> ListedBuilder {
        ListedBuilder(Vec::with_capacity(cap))
    }

    pub fn len(&self) -> usize {
        self.0.keys.len()
    }

    fn has(&self, key: u64) -> bool {
        let b = (key >> 56) as usize;
        let start = self.0.buckets[b] as usize;
        let end = self.0.buckets[b + 1] as usize;
        self.0.keys[start..end].binary_search(&key).is_ok()
    }
}

fn folded(name: &str) -> impl Iterator<Item = char> + '_ {
    name.chars().flat_map(char::to_lowercase)
}

/// Fast non-cryptographic 64-bit hash (FNV-1a + splitmix64 finalizer), folding case without allocating.
fn name_key(name: &str) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    let mut h = OFFSET_BASIS;
    if name.is_ascii() {
        for b in name.bytes() {
            h ^= u64::from(b.to_ascii_lowercase());
            h = h.wrapping_mul(PRIME);
        }
    } else {
        for c in folded(name) {
            let v = u32::from(c);
            if v < 0x80 {
                h ^= u64::from(v);
                h = h.wrapping_mul(PRIME);
            } else {
                for b in v.to_le_bytes() {
                    h ^= u64::from(b);
                    h = h.wrapping_mul(PRIME);
                }
            }
        }
    }
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

impl FromIterator<ArtistRef> for Blocked {
    fn from_iter<I: IntoIterator<Item = ArtistRef>>(artists: I) -> Self {
        let artists: Vec<ArtistRef> = artists.into_iter().collect();
        Self {
            ids: artists.iter().filter_map(|a| a.id.clone()).collect(),
            names: artists.iter().map(|a| name_key(&a.name)).collect(),
            artists,
            ai: None,
        }
    }
}

impl Serialize for Blocked {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.artists.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Blocked {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut artists = Vec::new();
        super::read_seq_each(deserializer, |artist| artists.push(artist))?;
        Ok(artists.into_iter().collect())
    }
}

impl Blocked {
    pub fn artists(&self) -> &[ArtistRef] {
        &self.artists
    }

    /// Holds what Block AI music leaves out, sparing `spared`'s artists;
    /// `None` drops it all, list and labels, as the switch goes off.
    pub fn hold_ai(&mut self, spared: Option<&Blocked>) {
        match spared {
            Some(spared) => Arc::make_mut(self.ai.get_or_insert_default()).spared = spared.clone(),
            None => self.ai = None,
        }
    }

    /// `from`'s hold, as restoring a backup keeps the run's, sparing `spared`.
    pub fn carry_ai(&mut self, from: &Blocked, spared: &Blocked) {
        self.ai.clone_from(&from.ai);
        if self.ai.is_some() {
            self.hold_ai(Some(spared));
        }
    }

    /// Songs by the list's artists are left out too, as the user's own are.
    pub fn set_ai_list(&mut self, listed: Listed) {
        if let Some(hold) = &mut self.ai {
            Arc::make_mut(hold).listed = Some(listed);
        }
    }

    pub fn ai_list(&self) -> Option<Listed> {
        self.ai.as_ref()?.listed.clone()
    }

    /// Songs YouTube labels AI are left out too, unless by a spared artist.
    pub fn tag(&mut self, ids: &[String]) {
        if let Some(hold) = &mut self.ai {
            Arc::make_mut(hold).tagged.extend(ids.iter().cloned());
        }
    }

    pub fn is_tagged(&self, id: &str) -> bool {
        self.ai
            .as_ref()
            .is_some_and(|hold| hold.tagged.contains(id))
    }

    /// The artist "Mark as AI" acts on and whether they're spared, none while
    /// Block AI music is off. Never one blocked by hand, as sparing can't unblock.
    pub fn ai_artist<'a>(&self, track: &'a Track) -> Option<(&'a ArtistRef, bool)> {
        let hold = self.ai.as_deref()?;
        let list = hold.listed.as_ref();
        let mut first_spared: Option<&'a ArtistRef> = None;
        let mut first_open: Option<&'a ArtistRef> = None;
        for a in &track.artists {
            if self.matches_id(a) {
                continue;
            }
            let key = name_key(&a.name);
            if self.matches_name(a, key) {
                continue;
            }
            first_open.get_or_insert(a);
            if hold.spared.matches_keyed(a, key) {
                first_spared.get_or_insert(a);
            } else if list.is_some_and(|l| l.has(key)) {
                return Some((a, false));
            }
        }
        // Any spared artist is offered back, as their songs' labels are never asked about.
        if let Some(spared) = first_spared {
            return Some((spared, true));
        }
        first_open
            .filter(|_| hold.tagged.contains(&track.id))
            .map(|a| (a, false))
    }

    fn blocks_none(&self) -> bool {
        let holds_none = |hold: &AiHold| hold.listed.is_none() && hold.tagged.is_empty();
        self.artists.is_empty() && self.ai.as_deref().is_none_or(holds_none)
    }

    /// The same artist by ID or by name, among those the user blocked.
    pub fn matches(&self, artist: &ArtistRef) -> bool {
        self.matches_keyed(artist, name_key(&artist.name))
    }

    fn matches_keyed(&self, artist: &ArtistRef, key: u64) -> bool {
        self.matches_id(artist) || self.matches_name(artist, key)
    }

    fn matches_id(&self, artist: &ArtistRef) -> bool {
        artist.id.as_ref().is_some_and(|id| self.ids.contains(id))
    }

    fn matches_name(&self, artist: &ArtistRef, key: u64) -> bool {
        self.names.contains(&key)
            // A hash alone could collide.
            && (self.artists.iter()).any(|b| folded(&b.name).eq(folded(&artist.name)))
    }

    /// Whether any of the song's artists is blocked, or listed and not spared,
    /// or YouTube labels it AI and none of its artists is spared.
    pub fn has(&self, track: &Track) -> bool {
        if self.blocks_none() {
            return false;
        }
        let hold = self.ai.as_deref();
        let tagged = hold.is_some_and(|h| h.tagged.contains(&track.id));
        let listed = hold.and_then(|h| h.listed.as_ref());
        let spared_set = hold.map(|h| &h.spared).filter(|s| !s.artists.is_empty());
        let mut any_spared = false;
        for a in &track.artists {
            if self.matches_id(a) {
                return true;
            }
            let key = name_key(&a.name);
            if self.matches_name(a, key) {
                return true;
            }
            if spared_set.is_some_and(|s| s.matches_keyed(a, key)) {
                any_spared = true;
            } else if listed.is_some_and(|l| l.has(key)) {
                return true;
            }
        }
        tagged && !any_spared
    }

    /// Blocks `artist`, or unblocks it, returning whether it is now blocked.
    pub fn toggle(&mut self, artist: ArtistRef) -> bool {
        let blocking = !self.matches(&artist);
        let mut artists = std::mem::take(&mut self.artists);
        if blocking {
            artists.push(artist);
        } else {
            let unblocked: Self = [artist].into_iter().collect();
            artists.retain(|a| !unblocked.matches(a));
        }
        let ai = self.ai.take();
        *self = artists.into_iter().collect();
        self.ai = ai;
        blocking
    }

    /// Leaves out blocked and listed artists' songs but the one at `chosen`,
    /// returning its new index.
    pub fn leave_out(&self, tracks: &mut Vec<Track>, chosen: Option<usize>) -> Option<usize> {
        if self.blocks_none() {
            return chosen;
        }
        leave_out_matching(tracks, chosen, |track| self.has(track))
    }
}

/// Skip keeps explicit songs out of queues and radios; Hide strips them off pages too.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExplicitFilter {
    #[default]
    Off,
    Skip,
    Hide,
}

impl ExplicitFilter {
    pub fn index(self) -> i32 {
        self as i32
    }

    pub fn from_index(i: i32) -> Self {
        match i {
            1 => Self::Skip,
            2 => Self::Hide,
            _ => Self::Off,
        }
    }

    pub fn skips(self, track: &Track) -> bool {
        self != Self::Off && track.explicit
    }

    pub fn hides_explicit(self) -> bool {
        self == Self::Hide
    }
}

/// Compact song details kept in `settings.json` so blocked songs stay lightweight.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockedSong {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artists: String,
}

impl From<&Track> for BlockedSong {
    fn from(track: &Track) -> Self {
        Self {
            id: track.id.clone(),
            title: track.title.clone(),
            artists: track.artist_names(),
        }
    }
}

/// Songs that play only when chosen, oldest first; `ids` keeps lookups O(1).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlockedSongs {
    songs: Vec<BlockedSong>,
    ids: HashSet<String>,
}

impl FromIterator<BlockedSong> for BlockedSongs {
    fn from_iter<I: IntoIterator<Item = BlockedSong>>(items: I) -> Self {
        let mut songs = Vec::new();
        let mut ids = HashSet::new();
        for song in items {
            if !song.id.is_empty() && ids.insert(song.id.clone()) {
                songs.push(song);
            }
        }
        Self { songs, ids }
    }
}

impl Serialize for BlockedSongs {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.songs.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for BlockedSongs {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut songs = Vec::new();
        super::read_seq_each(deserializer, |song| songs.push(song))?;
        Ok(songs.into_iter().collect())
    }
}

impl BlockedSongs {
    pub fn songs(&self) -> &[BlockedSong] {
        &self.songs
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.songs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.songs.is_empty()
    }

    pub fn contains(&self, id: &str) -> bool {
        self.ids.contains(id)
    }

    pub fn has(&self, track: &Track) -> bool {
        self.ids.contains(&track.id)
    }

    /// Blocks `track`, returning whether it wasn't already blocked.
    pub fn block(&mut self, track: &Track) -> bool {
        if track.id.is_empty() || !self.ids.insert(track.id.clone()) {
            return false;
        }
        self.songs.push(BlockedSong::from(track));
        true
    }

    /// Unblocks `id`, returning whether it was blocked.
    pub fn unblock(&mut self, id: &str) -> bool {
        if !self.ids.remove(id) {
            return false;
        }
        self.songs.retain(|s| s.id != id);
        true
    }

    /// Blocks or unblocks `track`, returning whether it's blocked now.
    pub fn toggle(&mut self, track: &Track) -> bool {
        if self.contains(&track.id) {
            self.unblock(&track.id);
            false
        } else {
            self.block(track)
        }
    }

    /// Drops blocked songs except the one at `chosen`, returning its new index.
    pub fn leave_out(&self, tracks: &mut Vec<Track>, chosen: Option<usize>) -> Option<usize> {
        if self.ids.is_empty() {
            return chosen;
        }
        leave_out_matching(tracks, chosen, |track| self.has(track))
    }
}

/// Just enough of a card to list it in Settings, as settings.json keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HiddenCard {
    pub kind: CardKind,
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub subtitle: String,
}

impl From<&Card> for HiddenCard {
    fn from(card: &Card) -> Self {
        Self {
            kind: card.kind,
            id: card.id.clone(),
            title: card.title.clone(),
            subtitle: card.subtitle.clone(),
        }
    }
}

/// Most cards kept hidden; the oldest are shown again past it.
const HIDDEN_LIMIT: usize = 500;

const fn kind_index(kind: CardKind) -> usize {
    match kind {
        CardKind::Album => 0,
        CardKind::Playlist => 1,
        CardKind::Artist => 2,
        CardKind::Genre => 3,
        CardKind::Song => 4,
        CardKind::Podcast => 5,
    }
}

/// Cards hidden from Listen again, oldest first, keyed by kind and ID.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HiddenListenAgain {
    cards: VecDeque<HiddenCard>,
    keys: HashSet<(&'static str, String)>,
    /// Per-kind index for zero-allocation `contains` and `restore`.
    by_kind: [HashSet<String>; 6],
}

impl Serialize for HiddenListenAgain {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.cards.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for HiddenListenAgain {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut hidden = Self::default();
        super::read_seq_each(deserializer, |card| {
            hidden.push_unique(card);
        })?;
        Ok(hidden)
    }
}

impl HiddenListenAgain {
    pub fn cards(&self) -> &VecDeque<HiddenCard> {
        &self.cards
    }

    /// Kind (`CardKind::as_str`) and ID of each hidden card, for the Home feed.
    pub fn ids(&self) -> &HashSet<(&'static str, String)> {
        &self.keys
    }

    pub fn contains(&self, kind: CardKind, id: &str) -> bool {
        self.by_kind[kind_index(kind)].contains(id)
    }

    fn push_unique(&mut self, card: HiddenCard) -> bool {
        if card.id.is_empty() || !self.by_kind[kind_index(card.kind)].insert(card.id.clone()) {
            return false;
        }
        self.keys.insert((card.kind.as_str(), card.id.clone()));
        self.cards.push_back(card);
        if self.cards.len() > HIDDEN_LIMIT
            && let Some(old) = self.cards.pop_front()
        {
            self.by_kind[kind_index(old.kind)].remove(&old.id);
            self.keys.remove(&(old.kind.as_str(), old.id));
        }
        true
    }

    /// Hides `card`, returning the slim copy kept when it's new.
    pub fn hide(&mut self, card: &Card) -> Option<HiddenCard> {
        let entry = HiddenCard::from(card);
        self.push_unique(entry.clone()).then_some(entry)
    }

    pub fn restore(&mut self, kind: CardKind, id: &str) -> bool {
        if !self.by_kind[kind_index(kind)].remove(id) {
            return false;
        }
        self.keys.remove(&(kind.as_str(), id.to_owned()));
        self.cards.retain(|c| !(c.kind == kind && c.id == id));
        true
    }

    pub fn restore_at(&mut self, index: usize) -> bool {
        let Some(removed) = self.cards.remove(index) else {
            return false;
        };
        self.by_kind[kind_index(removed.kind)].remove(&removed.id);
        self.keys.remove(&(removed.kind.as_str(), removed.id));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn by(id: &str, artist: Option<&str>, name: &str) -> Track {
        Track {
            id: id.into(),
            artists: vec![ArtistRef {
                id: artist.map(Into::into),
                name: name.into(),
            }],
            ..Default::default()
        }
    }

    #[test]
    fn blocks_an_artist_by_id_or_name() {
        let mut blocked = Blocked::default();
        let tame = ArtistRef {
            id: Some("UC1".into()),
            name: "Tame Impala".into(),
        };
        assert!(blocked.toggle(tame.clone()));
        let by_name = by("a", None, "tame impala");
        let alias = by("b", Some("UC2"), "Tame Impala");
        let by_id = by("c", Some("UC1"), "Tame Impala & Friends");
        let other = by("d", Some("UC3"), "Pond");
        assert!(blocked.has(&by_name), "a row without an ID");
        assert!(blocked.has(&alias), "another ID for the same name");
        assert!(blocked.has(&by_id));
        assert!(!blocked.has(&other));
        let mut featuring = other.clone();
        featuring.artists.push(tame.clone());
        assert!(blocked.has(&featuring), "any of a song's artists");

        let mut kept = vec![by_name.clone(), other.clone(), by_name.clone()];
        let index = blocked.leave_out(&mut kept, Some(2));
        assert_eq!(
            kept.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["d", "a"]
        );
        assert_eq!(index, Some(1), "bar the one chosen");
        let mut kept = vec![by_name, other];
        assert_eq!(blocked.leave_out(&mut kept, None), None);
        assert_eq!(kept.len(), 1);

        assert!(
            !blocked.toggle(ArtistRef {
                id: Some("UC1".into()),
                name: "Renamed".into(),
            }),
            "unblocked by ID"
        );
        assert!(blocked.artists().is_empty() && !blocked.has(&by_id));
    }

    #[test]
    fn names_fold_case_but_keep_accents() {
        let blocked: Blocked = [ArtistRef {
            id: None,
            name: "Beyoncé".into(),
        }]
        .into_iter()
        .collect();
        assert!(blocked.has(&by("a", None, "BEYONCÉ")));
        // Deliberately stricter than liked-artist matching: a false hit hides songs.
        assert!(!blocked.has(&by("b", None, "Beyonce")));
    }

    #[test]
    fn listed_artists_are_left_out_but_never_blocked_or_saved() {
        let mut blocked = Blocked::default();
        blocked.set_ai_list(["Aria Vale"].into_iter().collect());
        assert!(
            blocked.ai_list().is_none(),
            "only while Block AI music holds it"
        );
        blocked.hold_ai(Some(&Blocked::default()));
        blocked.set_ai_list(["Aria Vale"].into_iter().collect());
        let listed = by("a", Some("UC1"), "ARIA VALE");
        let other = by("b", None, "Pond");
        assert!(blocked.has(&listed), "by name, whatever its case");
        assert!(!blocked.has(&other));
        let mut kept = vec![listed.clone(), other, listed.clone()];
        assert_eq!(blocked.leave_out(&mut kept, Some(2)), Some(1));
        assert_eq!(
            kept.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["b", "a"]
        );
        assert!(!blocked.matches(&listed.artists[0]), "menus block it still");
        assert!(blocked.toggle(listed.artists[0].clone()));
        assert!(!blocked.toggle(listed.artists[0].clone()));
        assert!(blocked.has(&listed), "toggling keeps the list");
        assert_eq!(serde_json::to_string(&blocked).unwrap(), "[]");
    }

    fn artist(name: &str) -> ArtistRef {
        ArtistRef {
            id: None,
            name: name.into(),
        }
    }

    /// Held with `listed` and `spared`, as while Block AI music is on.
    fn holding(blocked: &[&str], listed: &[&str], spared: &[&str]) -> Blocked {
        let mut held: Blocked = blocked.iter().map(|n| artist(n)).collect();
        let spared: Blocked = spared.iter().map(|n| artist(n)).collect();
        held.hold_ai(Some(&spared));
        held.set_ai_list(listed.iter().copied().collect());
        held
    }

    #[test]
    fn sparing_keeps_an_artist_blocked_by_hand_blocked() {
        let song = by("a", None, "Artist 0");
        assert!(holding(&["Artist 0"], &["Artist 0"], &["Artist 0"]).has(&song));
        assert!(
            !holding(&[], &["Artist 0"], &["artist 0"]).has(&song),
            "by name, whatever its case"
        );
        let mut by_two = song.clone();
        by_two.artists.push(artist("Artist 1"));
        let held = holding(&[], &["Artist 0", "Artist 1"], &["Artist 0"]);
        assert!(held.has(&by_two), "another listed artist still blocks");
    }

    #[test]
    fn leaves_songs_youtube_labels_ai_out_unless_their_artist_is_spared() {
        let mut held = holding(&[], &[], &[]);
        let labelled = by("t", Some("UC1"), "Aria Vale");
        assert!(!held.has(&labelled));
        held.tag(&["t".into()]);
        assert!(held.has(&labelled) && held.is_tagged("t"));
        assert!(
            !held.has(&by("c", Some("UC1"), "Aria Vale")),
            "another song by them"
        );
        assert_eq!(serde_json::to_string(&held).unwrap(), "[]", "never saved");

        let mut spared = holding(&[], &[], &["Aria Vale"]);
        spared.tag(&["t".into()]);
        assert!(!spared.has(&labelled));

        held.hold_ai(None);
        assert!(!held.has(&labelled) && !held.is_tagged("t"), "off forgets");
        held.tag(&["t".into()]);
        assert!(!held.is_tagged("t"), "nothing kept while off");
    }

    #[test]
    fn offers_to_spare_the_artist_holding_a_song_back() {
        let song = |id: &str, names: &[&str]| Track {
            id: id.into(),
            artists: names.iter().map(|n| artist(n)).collect(),
            ..Default::default()
        };
        let pick = |held: &Blocked, track: &Track| {
            held.ai_artist(track)
                .map(|(a, spared)| (a.name.clone(), spared))
        };
        let both = song("s", &["Mine", "Listed"]);
        assert_eq!(pick(&Blocked::default(), &both), None, "Block AI music off");
        let held = holding(&[], &["Listed"], &[]);
        assert_eq!(pick(&held, &both), Some(("Listed".to_owned(), false)));
        let held = holding(&[], &["Listed"], &["Listed"]);
        assert_eq!(pick(&held, &both), Some(("Listed".to_owned(), true)));
        let held = holding(&["Listed"], &["Listed"], &[]);
        assert_eq!(pick(&held, &both), None, "blocked by hand");
        assert_eq!(
            pick(&holding(&[], &[], &[]), &both),
            None,
            "neither listed nor labelled"
        );

        let mut held = holding(&[], &[], &["Listed"]);
        held.tag(&["s".into()]);
        assert_eq!(
            pick(&held, &both),
            Some(("Listed".to_owned(), true)),
            "the one sparing it"
        );
        let mut held = holding(&[], &[], &[]);
        held.tag(&["s".into()]);
        assert_eq!(
            pick(&held, &both),
            Some(("Mine".to_owned(), false)),
            "the first"
        );
        let held = holding(&[], &[], &["Listed"]);
        assert_eq!(
            pick(&held, &both),
            Some(("Listed".to_owned(), true)),
            "spared, though neither listed nor labelled now"
        );
    }

    #[test]
    fn spared_artists_round_trip_and_older_settings_have_none() {
        use crate::settings::Settings;
        let mut settings = Settings::default();
        settings.spared_artists.toggle(ArtistRef {
            id: Some("UC1".into()),
            name: "Tame Impala".into(),
        });
        settings.spared_artists.toggle(artist("Pond"));
        let json = serde_json::to_vec(&settings).unwrap();
        assert_eq!(Settings::parse(&json), settings);
        assert!(Settings::parse(b"{}").spared_artists.artists().is_empty());
        let file = br#"{"spared_artists": [{"id": "UC1", "name": "Tame Impala"}, {"id": 3}, {"name": "Pond"}]}"#;
        assert_eq!(
            Settings::parse(file).spared_artists,
            settings.spared_artists,
            "one that won't read loses only itself"
        );
    }

    #[test]
    fn blocked_artists_round_trip_and_older_settings_have_none() {
        use crate::settings::Settings;
        let mut settings = Settings::default();
        settings.blocked_artists.toggle(ArtistRef {
            id: Some("UC1".into()),
            name: "Tame Impala".into(),
        });
        let json = serde_json::to_vec(&settings).unwrap();
        assert_eq!(Settings::parse(&json), settings);
        assert!(Settings::parse(b"{}").blocked_artists.artists().is_empty());
        let file = br#"{"blocked_artists": [{"id": "UC1", "name": "Tame Impala"}, {"id": 3}]}"#;
        assert_eq!(
            Settings::parse(file).blocked_artists,
            settings.blocked_artists,
            "one that won't read loses only itself"
        );
    }

    #[test]
    fn blocks_and_unblocks_individual_songs() {
        let mut songs = BlockedSongs::default();
        let a = Track {
            title: "Song A".into(),
            ..by("a", Some("UC1"), "Artist")
        };
        let b = Track {
            title: "Song B".into(),
            ..by("b", Some("UC2"), "Other")
        };
        assert!(songs.block(&a));
        assert!(!songs.block(&a), "deduplicated by ID");
        assert!(songs.contains("a") && songs.has(&a) && !songs.has(&b));
        assert_eq!(songs.songs()[0].title, "Song A");
        assert_eq!(songs.songs()[0].artists, "Artist");

        let mut list = vec![a.clone(), b.clone(), a.clone()];
        assert_eq!(songs.leave_out(&mut list, Some(2)), Some(1));
        assert_eq!(
            list.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["b", "a"]
        );

        assert!(!songs.toggle(&a));
        assert!(!songs.contains("a") && songs.is_empty());
        assert!(songs.toggle(&b));
        assert!(songs.unblock("b"));
        assert!(!songs.unblock("b"));
    }

    #[test]
    fn blocked_songs_round_trip_and_drop_corrupt_entries() {
        let json = r#"[
            {"id": "v1", "title": "Track", "artists": "Band"},
            {"id": "", "title": "Empty ID"},
            {"id": 123},
            {"id": "v1", "title": "Duplicate"}
        ]"#;
        let songs: BlockedSongs = serde_json::from_str(json).unwrap();
        assert_eq!(songs.len(), 1);
        assert!(songs.contains("v1"));
        assert_eq!(songs.songs()[0].title, "Track");

        let round: BlockedSongs =
            serde_json::from_str(&serde_json::to_string(&songs).unwrap()).unwrap();
        assert_eq!(round, songs);
    }

    #[test]
    fn explicit_filter_skips_explicit_tracks() {
        let clean = Track {
            id: "c".into(),
            title: "Clean".into(),
            explicit: false,
            ..Default::default()
        };
        let dirty = Track {
            id: "e".into(),
            title: "Explicit".into(),
            explicit: true,
            ..Default::default()
        };

        assert!(!ExplicitFilter::Off.skips(&dirty));
        assert!(ExplicitFilter::Skip.skips(&dirty) && !ExplicitFilter::Skip.hides_explicit());
        assert!(ExplicitFilter::Hide.skips(&dirty) && ExplicitFilter::Hide.hides_explicit());
        assert!(!ExplicitFilter::Hide.skips(&clean));

        for filter in [
            ExplicitFilter::Off,
            ExplicitFilter::Skip,
            ExplicitFilter::Hide,
        ] {
            assert_eq!(ExplicitFilter::from_index(filter.index()), filter);
        }
    }

    #[test]
    fn hidden_listen_again_hides_dedups_and_restores() {
        let mut hidden = HiddenListenAgain::default();
        assert!(hidden.cards().is_empty());
        assert!(!hidden.restore_at(0));
        assert!(!hidden.restore_at(usize::MAX));

        let blank = Card::bare(CardKind::Song, "", "Blank");
        assert_eq!(hidden.hide(&blank), None);
        assert!(hidden.cards().is_empty());

        let track = Track {
            title: "Song A".into(),
            thumb: Some("https://i.ytimg.com/s1.jpg".into()),
            ..by("s1", Some("UC1"), "Artist")
        };
        let song_card = Card::song(&track);
        let first = hidden.hide(&song_card).unwrap();
        assert_eq!(
            first,
            HiddenCard {
                kind: CardKind::Song,
                id: "s1".into(),
                title: "Song A".into(),
                subtitle: "Artist".into(),
            }
        );
        assert_eq!(hidden.hide(&song_card), None);

        let mut album = Card::bare(CardKind::Album, "shared", "Album");
        album.subtitle = "2026".into();
        album.thumb = Some("https://i.ytimg.com/alb.jpg".into());
        let playlist = Card::bare(CardKind::Playlist, "shared", "Mix");
        assert!(hidden.hide(&album).is_some());
        assert!(hidden.hide(&album).is_none());
        assert!(hidden.hide(&playlist).is_some());
        assert_eq!(hidden.cards().len(), 3);
        assert!(hidden.contains(CardKind::Song, "s1"));
        assert!(hidden.contains(CardKind::Album, "shared"));
        assert!(hidden.contains(CardKind::Playlist, "shared"));
        assert!(!hidden.contains(CardKind::Song, "shared"));

        // restoring one kind leaves another kind with the same ID hidden
        assert!(hidden.restore(CardKind::Album, "shared"));
        assert!(!hidden.restore(CardKind::Album, "shared"));
        assert!(!hidden.contains(CardKind::Album, "shared"));
        assert!(hidden.contains(CardKind::Playlist, "shared"));
        assert!(hidden.restore(CardKind::Playlist, "shared"));
        assert!(!hidden.contains(CardKind::Playlist, "shared"));

        assert!(!hidden.restore_at(99));
        assert!(!hidden.restore_at(usize::MAX));
        assert!(hidden.restore_at(0));
        assert!(hidden.cards().is_empty() && hidden.ids().is_empty());
    }

    #[test]
    fn hidden_listen_again_drops_the_oldest_past_its_limit() {
        let mut hidden = HiddenListenAgain::default();
        for i in 0..=HIDDEN_LIMIT {
            hidden.hide(&Card::bare(CardKind::Song, format!("s{i}"), "Song"));
        }
        assert_eq!(hidden.cards().len(), HIDDEN_LIMIT);
        assert_eq!(hidden.ids().len(), HIDDEN_LIMIT);
        assert!(!hidden.contains(CardKind::Song, "s0"));
        assert!(hidden.contains(CardKind::Song, &format!("s{HIDDEN_LIMIT}")));
    }

    #[test]
    fn hidden_listen_again_round_trips_slim_and_skips_corrupt_entries() {
        let mut hidden = HiddenListenAgain::default();
        let track = Track {
            title: "Track".into(),
            thumb: Some("https://i.ytimg.com/v1.jpg".into()),
            ..by("v1", Some("UC1"), "Band")
        };
        hidden.hide(&Card::song(&track));
        let serialized = serde_json::to_string(&hidden).unwrap();
        assert!(!serialized.contains("thumb") && !serialized.contains("track"));
        let round: HiddenListenAgain = serde_json::from_str(&serialized).unwrap();
        assert_eq!(round, hidden);
        assert!(round.contains(CardKind::Song, "v1"));

        let messy = r#"[
            {"kind": "Album", "id": "a1", "title": "First", "subtitle": "Band", "thumb": "https://x/t.jpg", "track": null},
            {"kind": "Album", "id": "", "title": "Empty ID"},
            {"kind": "Album", "id": 123},
            {"kind": "Unknown", "id": "bad"},
            {"kind": "Album", "id": "a1", "title": "Duplicate"},
            {"kind": "Playlist", "id": "a1"},
            {"kind": "Song", "id": "s2", "title": "Two"}
        ]"#;
        let parsed: HiddenListenAgain = serde_json::from_str(messy).unwrap();
        assert_eq!(parsed.cards().len(), 3);
        assert_eq!(parsed.cards()[0].kind, CardKind::Album);
        assert_eq!(parsed.cards()[0].title, "First");
        assert_eq!(parsed.cards()[1].kind, CardKind::Playlist);
        assert_eq!(parsed.cards()[1].title, "");
        assert_eq!(parsed.cards()[2].kind, CardKind::Song);
        assert!(parsed.contains(CardKind::Playlist, "a1") && parsed.contains(CardKind::Song, "s2"));

        let reslim = serde_json::to_string(&parsed).unwrap();
        assert!(!reslim.contains("thumb") && !reslim.contains("track"));
        assert_eq!(
            serde_json::from_str::<HiddenListenAgain>(&reslim).unwrap(),
            parsed
        );
    }
}
