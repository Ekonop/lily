//! The state `App` keeps behind its `RefCell`: the page and its history, the
//! queue, and the playing track's progress, which every part of the app reads.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    ops::Range,
    rc::Rc,
    sync::{Arc, Mutex, PoisonError},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use tokio::task::AbortHandle;

use super::{account, library, now_playing, playback, session};
use crate::{
    api::{self, Card, Page, Route, Track},
    downloads::{DownloadError, Downloads},
    lru::LruCache,
    queue::Queue,
    settings::{self, Settings},
    streams::{ResolvedStream, sabr::Cancel},
};

pub(super) const PLAYED_LIMIT: usize = 1_000;
/// Streams resolved ahead that are kept.
const PREFETCH_LIMIT: usize = 24;
const NAV_HISTORY_LIMIT: usize = 64;
/// Songs remembered as not labelled AI.
const AI_UNLABELLED_LIMIT: usize = 512;

// Drops oldest navigation history entries past `NAV_HISTORY_LIMIT`.
fn cap_history(stack: &mut Vec<HistoryEntry>) {
    if stack.len() > NAV_HISTORY_LIMIT {
        let excess = stack.len() - NAV_HISTORY_LIMIT;
        stack.drain(..excess);
    }
}

/// Song IDs heard this run, evicting the oldest past `PLAYED_LIMIT`.
#[derive(Default)]
pub(super) struct Played {
    ids: VecDeque<Arc<str>>,
    set: HashSet<Arc<str>>,
}

impl Played {
    pub(super) fn record(&mut self, id: &str) {
        if self.set.contains(id) {
            return;
        }
        if self.ids.len() >= PLAYED_LIMIT
            && let Some(evicted) = self.ids.pop_front()
        {
            self.set.remove(evicted.as_ref());
        }
        let owned: Arc<str> = Arc::from(id);
        self.set.insert(Arc::clone(&owned));
        self.ids.push_back(owned);
    }

    pub(super) fn contains(&self, id: &str) -> bool {
        self.set.contains(id)
    }
}

pub(super) struct HistoryEntry {
    pub(super) route: Route,
    pub(super) scroll: f32,
}

/// Freshness, LRU access order, and write version for one cached page entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PageStamp {
    /// Wall-clock Unix seconds when fetched (`0` = expired / forced refresh).
    pub(super) fetched_at: u64,
    // Monotonic access sequence used for page-cache access-LRU eviction.
    pub(super) touched: u64,
    /// Monotonic write version so refresh/continuation replies match their baseline.
    pub(super) version: u64,
    /// Stays constant across continuation batches; changes on fresh loads or edits.
    pub(super) first_version: u64,
}

/// Short-lived in-memory cache for `Route::History`, keyed by play and edit counters.
pub(super) struct HistoryCache {
    pub(super) page: Rc<Page>,
    pub(super) plays: u64,
    pub(super) edits: u64,
    pub(super) fetched_at: Instant,
}

/// Waiter callback notified on the UI thread when a coalesced page load finishes.
pub(super) type PageWaiter = Box<dyn FnOnce(&Rc<super::App>, api::Result<Rc<Page>>)>;

/// In-flight page load or refresh shared by concurrent callers for one route.
pub(super) struct InFlightPage {
    pub(super) account: u64,
    pub(super) ticket: u64,
    pub(super) abort: AbortHandle,
    pub(super) waiters: Vec<PageWaiter>,
}

impl PageStamp {
    pub(super) fn unix_now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }

    pub(super) fn mark_fresh(&mut self) {
        self.fetched_at = Self::unix_now();
    }
}

#[derive(Default)]
pub(super) struct Playback {
    pub(super) generation: u64,
    pub(super) started: bool,
    pub(super) duration: f64,
    pub(super) failures: u32,
    /// The song the user last chose, which a dislike found later never skips.
    pub(super) picked: String,
    pub(super) prefetched: HashMap<String, (ResolvedStream, Instant)>,
    pub(super) prefetching: HashSet<String>,
    pub(super) extending: bool,
    /// Bumped as a radio on its way to carry the queue on is dropped, so its
    /// answer is too, without touching a playlist's rest.
    pub(super) radio_generation: u64,
    /// Autoplay's radio seed and its entries' uids once landed, dropped with them
    /// should the seed be disliked or blocked before any entry from the radio's first uid on plays.
    pub(super) autoplayed: Option<(String, Option<Range<u64>>)>,
    /// The generation stopped on a song skipped past while a radio was on
    /// its way, so that radio carries on from it as it lands.
    pub(super) skip_waits: Option<u64>,
    /// When the current track was asked for, to time the first sound.
    pub(super) requested_at: Option<Instant>,
    pub(super) current_premium: bool,
    /// The current track's stream and when it was resolved, for a replay to
    /// take from the player's memory (`App::held_stream`).
    pub(super) playing: Option<(String, ResolvedStream, Instant)>,
    /// A track whose Premium stream failed and plays the free one instead.
    pub(super) force_free: Option<String>,
    /// Where a track is to start: restored from the last run, sought to
    /// before it sounds, or where a Premium retry or dropped connection left
    /// off. Kept until it sounds, so a load that fails starts there again.
    pub(super) resume: Option<(String, f64)>,
    /// The generation whose play is already recorded: a free-stream retry
    /// carrying on a song, so its start is not a second play.
    pub(super) play_recorded: Option<u64>,
    /// The song a Cast receiver had already counted when casting ended, so
    /// playing it on here carries that play rather than counting it again.
    pub(super) handed_back: Option<String>,
    pub(super) listening: session::Listening,
    /// The next track, queued in the player for gapless playback, and when
    /// its stream was resolved.
    pub(super) queued: Option<(String, ResolvedStream, Instant)>,
    /// The player could not open the queued stream, so `unqueue` drops it. Only
    /// a flag: the event may be late, and a track queued since just resolves again.
    pub(super) queued_failed: bool,
    /// The track last tried for queueing, so a failure is not retried
    /// every tick; it then loads as usual when the current one ends.
    pub(super) queue_tried: Option<String>,
    /// A dropped song, its reopen tries, and whether it carried on once online.
    pub(super) reopen: Option<(String, u32, bool)>,
    /// Play generation for which deferred autoplay radio has already been requested.
    pub(super) autoplay_tried_gen: Option<u64>,
    /// Seed video ID whose autoplay radio returned zero usable tracks.
    pub(super) exhausted_autoplay_seed: Option<String>,
    // counter backing monotonic non-zero playback item IDs
    next_item_id: u64,
    // item ID of the track currently loaded in the audio engine (0 when unset)
    pub(super) playing_item_id: u64,
    // item ID of the gaplessly queued next track, if any
    pub(super) queued_item_id: Option<u64>,
    // true when the current play came from an in-memory replay copy
    pub(super) playing_from_memory_copy: bool,
    // serving client chosen on mid-stream URL refresh, keyed by playback item ID
    pub(super) refreshed_clients: Arc<Mutex<HashMap<u64, Option<&'static str>>>>,
    // music video ID already attempted for song-version substitution
    pub(super) version_tried: Option<String>,
}

impl Playback {
    // hand out the next non-zero playback item ID for stats tracking
    pub(super) fn alloc_item_id(&mut self) -> u64 {
        self.next_item_id = self.next_item_id.wrapping_add(1);
        if self.next_item_id == 0 {
            self.next_item_id = 1;
        }
        self.next_item_id
    }

    // keep only refreshed client entries for the playing and queued items
    pub(super) fn prune_refreshed_clients(&self) {
        let playing = self.playing_item_id;
        let queued = self.queued_item_id.unwrap_or(0);
        let mut clients = self
            .refreshed_clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        clients.retain(|&id, _| id != 0 && (id == playing || id == queued));
    }

    /// Forgets the track queued in the player, so the next one is queued
    /// afresh. The player's own copy is dropped with `Player::clear_next`.
    pub(super) fn forget_queued(&mut self) {
        self.queued = None;
        self.queued_item_id = None;
        self.queued_failed = false;
        self.queue_tried = None;
        self.prune_refreshed_clients();
    }

    /// `forget_queued`, but keeps the stream as prefetched so it isn't asked for
    /// again. Not for a quality change or a Premium retry, which must drop it.
    pub(super) fn unqueue(&mut self) {
        if let Some((id, stream, at)) = self.queued.take()
            && !self.queued_failed
        {
            self.store_prefetched_at(id, stream, at, None, false);
        }
        self.forget_queued();
    }

    /// Makes `id` the playing stream, keeping the one it replaces as
    /// prefetched, so Previous plays it without asking YouTube again.
    pub(super) fn set_playing(&mut self, id: String, stream: ResolvedStream, at: Instant) {
        if let Some((old, old_stream, old_at)) = self.playing.replace((id, stream, at))
            && self.playing.as_ref().is_some_and(|(id, ..)| *id != old)
            // Its URL may have been refused past the first megabyte.
            && !old_stream.client.is_some_and(crate::streams::is_cut_off)
        {
            self.store_prefetched_at(old, old_stream, old_at, None, false);
        }
    }

    pub(super) fn has_prefetched(&self, id: &str) -> bool {
        self.prefetched
            .get(id)
            .is_some_and(|(_, at)| at.elapsed() < playback::PREFETCH_FRESH)
    }

    pub(super) fn take_prefetched(&mut self, id: &str) -> Option<(ResolvedStream, Instant)> {
        self.prefetched
            .remove(id)
            .filter(|(_, at)| at.elapsed() < playback::PREFETCH_FRESH)
    }

    /// Counts a try at opening `id` again after its connection dropped,
    /// where the sound got to should it have started, and returns the tries.
    pub(super) fn reopen_try(&mut self, id: &str, position: f64) -> u32 {
        if self.started {
            self.resume = Some((id.to_owned(), position));
            self.play_recorded = Some(self.generation);
        }
        let (_, tries, _) = match &mut self.reopen {
            Some(reopen) if reopen.0 == id => reopen,
            slot => slot.insert((id.to_owned(), 0, false)),
        };
        *tries += 1;
        *tries
    }

    pub(super) fn reopening(&self, id: &str) -> bool {
        self.reopen.as_ref().is_some_and(|(r, ..)| r == id)
    }

    /// Whether the song reopening may yet carry on by itself.
    pub(super) fn may_carry_on(&self) -> bool {
        self.reopen.as_ref().is_some_and(|(.., carried)| !carried)
    }

    /// A full run of tries again, as the network is back.
    pub(super) fn carry_on(&mut self) {
        if let Some((_, tries, carried)) = &mut self.reopen {
            *tries = 0;
            *carried = true;
        }
    }

    /// A song the user chose gets a real try: failures and its refusal are
    /// forgotten, and a drop may carry on again.
    pub(super) fn chosen(&mut self, id: &str) {
        self.failures = 0;
        id.clone_into(&mut self.picked);
        crate::streams::forget_refusal(id);
        if let Some((.., carried)) = &mut self.reopen {
            *carried = false;
        }
    }

    /// Whether the radio a skip stopped for has landed, or failed; true once.
    pub(super) fn skip_due(&mut self) -> bool {
        !self.extending && self.skip_waits.take() == Some(self.generation)
    }

    /// Forgets autoplay's radio once the entry `uid` playing is among or past it.
    pub(super) fn reach(&mut self, uid: Option<u64>) {
        (self.autoplayed).take_if(|(_, radio)| {
            radio
                .as_ref()
                .zip(uid)
                .is_some_and(|(radio, uid)| uid >= radio.start)
        });
    }

    /// Keeps the stream for `id`, dropping stale ones such as tracks skipped
    /// past, and the oldest past `PREFETCH_LIMIT`, as songs hovered are kept
    /// too. Only the newest, and `spare`, keep their first bytes; an older
    /// one's warm-up still running fills a cell nothing else holds.
    pub(super) fn store_prefetched(
        &mut self,
        id: String,
        stream: ResolvedStream,
        spare: Option<&str>,
    ) {
        self.store_prefetched_at(id, stream, Instant::now(), spare, true);
    }

    // Enforces `PREFETCH_LIMIT`, drops stale entries, and strips `head` from non-spared streams.
    pub(super) fn store_prefetched_at(
        &mut self,
        id: String,
        mut stream: ResolvedStream,
        at: Instant,
        spare: Option<&str>,
        keep_head: bool,
    ) {
        if !keep_head {
            stream.head = Default::default();
        }
        let prefetched = &mut self.prefetched;
        prefetched.retain(|_, (_, saved_at)| saved_at.elapsed() < playback::PREFETCH_FRESH);
        if at.elapsed() >= playback::PREFETCH_FRESH {
            return;
        }
        while prefetched.len() >= PREFETCH_LIMIT && !prefetched.contains_key(&id) {
            let Some(oldest) = (prefetched.iter())
                .min_by_key(|(_, (_, saved_at))| *saved_at)
                .map(|(old, _)| old.clone())
            else {
                break;
            };
            prefetched.remove(&oldest);
        }
        for (old, (existing, _)) in prefetched.iter_mut() {
            if spare != Some(old.as_str()) {
                existing.head = Default::default();
            }
        }
        prefetched.insert(id, (stream, at));
    }
}

pub(super) struct State {
    pub(super) settings: Settings,
    pub(super) signed_in: bool,
    // true while acting as a brand channel rather than the login's own
    pub(super) brand_channel: bool,
    /// Bumped on every sign-in and sign-out, so a personal feed fetched for
    /// one account is never cached or saved under the next.
    pub(super) account: u64,
    pub(super) route: Route,
    pub(super) back: Vec<HistoryEntry>,
    pub(super) forward: Vec<HistoryEntry>,
    pub(super) page: Rc<Page>,
    pub(super) page_generation: u64,
    /// Bumped by each `show_page`, so an off-UI sort a later one supersedes drops; edits, appends
    /// and adopted refreshes don't bump it, so that sort re-shows if `page` changed meanwhile.
    pub(super) sort_generation: u64,
    /// Bumped by each edit to a playlist's page, by its route, so a refresh
    /// fetched from before one doesn't put back what it changed.
    pub(super) page_edits: HashMap<Route, u64>,
    /// In-flight initial page fetches coalesced per route.
    pub(super) page_loads: HashMap<Route, InFlightPage>,
    /// In-flight background refreshes coalesced per route (also joined by Home reload).
    pub(super) page_refreshes: HashMap<Route, InFlightPage>,
    pub(super) restore_scroll: Option<f32>,
    /// The page, by its generation, whose next step waits for its rows to
    /// near their end.
    pub(super) more_paused: Option<u64>,
    pub(super) queue: Queue<Track>,
    /// Bumped as the queue is replaced or cleared, so tracks fetched for one
    /// never join the next.
    pub(super) queue_generation: u64,
    pub(super) playback: Playback,
    pub(super) lyrics: now_playing::lyrics::Lyrics,
    /// Where songs are sung, for Automix; `None` while asking, untimed or
    /// failed.
    pub(super) sung_spans: HashMap<String, Option<now_playing::lyrics::FoundSung>>,
    /// The `sung_spans` lookups in flight by song (`true` = network phase, `false` = disk phase).
    pub(super) sung_fetching: HashMap<String, (bool, AbortHandle)>,
    /// Tracks already checked locally for sung spans while network fetch was barred.
    pub(super) sung_local_checked: HashSet<String>,
    pub(super) suggest_generation: u64,
    pub(super) page_cache: HashMap<Route, (Rc<Page>, PageStamp)>,
    pub(super) page_access_seq: u64,
    pub(super) page_stamp_seq: u64,
    /// Persistent 512-entry LRU mapping music video IDs to their song versions.
    pub(super) song_versions: settings::SongVersionsCache,
    pub(super) song_versions_dirty: bool,
    /// In-flight video-to-song version lookups, aborted on skip or stop.
    pub(super) song_versions_looking: HashMap<String, AbortHandle>,
    /// AI label lookups in flight by song, and the IDs a yes leaves out: the
    /// song and any video it would play in place of.
    pub(super) ai_label_looking: HashMap<String, (AbortHandle, Vec<String>)>,
    /// Songs YouTube doesn't label AI, or failed on: `true` once, retried as it starts.
    pub(super) ai_unlabelled: LruCache<String, bool>,
    pub(super) history: settings::History,
    pub(super) episodes: settings::Episodes,
    /// While History shows: the generation it was opened at, which reshowing
    /// it keeps, and whether it is the account's rather than this PC's.
    pub(super) history_shown: Option<(u64, bool)>,
    /// Bumped on plays so `history_cache` invalidates once a new play lands.
    pub(super) history_plays: u64,
    /// Short-lived 60 s cache of `Route::History` across rapid tab switches.
    pub(super) history_cache: Option<HistoryCache>,
    /// Song IDs heard this run (capped at `PLAYED_LIMIT`), so radios prefer unheard tracks.
    pub(super) played: Played,
    pub(super) searches: settings::Searches,
    pub(super) smart: playback::smart_shuffle::Smart,
    /// Bumped as the playing song changes or is rated, so a rating fetched
    /// before then is not shown.
    pub(super) rating_generation: u64,
    // rating generation waiting to fetch once a deferred song actually sounds
    pub(super) owed_rating: Option<u64>,
    // song ID whose rating lookup was deferred while offline
    pub(super) deferred_rating: Option<String>,
    /// Ratings set or read fresh this session, ahead of what a row's list said.
    pub(super) ratings: Ratings,
    /// The song being saved to a playlist, and the playlists offered.
    pub(super) saving: Option<(String, Vec<api::PlaylistOption>)>,
    /// Bumped by each song menu asking whether its song is in the library,
    /// so an answer for one asked before is dropped.
    pub(super) song_library_generation: u64,
    /// What the last answer said: by account, the song, its library state
    /// and when it was heard.
    pub(super) song_library: Option<(u64, String, api::SongLibrary, Instant)>,
    pub(super) artwork_accent: Option<slint::Color>,
    pub(super) scrobbler: account::scrobble::Scrobbler,
    pub(super) downloads: Downloads,
    /// Songs waiting to download; the first is downloading while `downloading` isn't cancelled.
    pub(super) download_queue: VecDeque<Track>,
    /// The song downloading and what stops it, its id kept past a cancel so Remove all spares its files.
    pub(super) downloading: Option<(String, Arc<Cancel>)>,
    /// Songs queued since the queue was last empty, for "n of m".
    pub(super) download_total: usize,
    /// The album or playlist page the latest batch was started from.
    pub(super) download_page: Option<Route>,
    /// Batch deletes under way; downloads wait so a late delete can't take a fresh file.
    pub(super) removing_downloads: u32,
    /// Songs whose download failed this run, by ID.
    pub(super) download_failed: HashMap<String, FailedDownload>,
    /// Queued downloads wait for the network to come back.
    pub(super) download_paused_offline: bool,
    /// The disk filled, so queued songs wait rather than each failing.
    pub(super) download_out_of_room: bool,
    /// The sidebar's playlists in YouTube's order; `list_library` puts the pinned first.
    pub(super) library: Vec<Card>,
    /// IDs whose save or subscribe is still being answered, so a second click
    /// is ignored.
    pub(super) library_edits: HashSet<String>,
    /// Bumped by each save or subscribe shown, so a page fetched before one
    /// keeps what it set.
    pub(super) library_revision: u64,
    /// Bumped by each `load_library`, so only the latest answer is shown.
    pub(super) library_generation: u64,
    pub(super) sleep: Option<playback::sleep::Sleep>,
    pub(super) replay_curves: now_playing::replays::ReplayCurves,
    /// Release Radar is reading artists' pages.
    pub(super) radar_reading: bool,
    /// When automatic Release Radar last finished, and the `artists_revision` then.
    pub(super) radar_refreshed_at: Option<(Instant, u64)>,
    /// Replay's plays since its last save.
    pub(super) replay: settings::Plays,
    /// Replay's periods as last read, which its pills offer.
    pub(super) replay_periods: Vec<api::ReplayPeriod>,
    /// Home's mood chips as the plain feed last listed them, which its pills offer.
    pub(super) home_chips: Vec<api::HomeChip>,
    /// The year Replay last showed, which its story tells.
    pub(super) replay_story: Option<library::replay::Story>,
    /// Cached Replay stories and artist portrait lookup state.
    pub(super) replay_cache: library::replay::ReplayViewCache,
    /// Active Replay Story soundtrack session and mute override.
    pub(super) story_soundtrack: Option<playback::story::StorySoundtrack>,
    pub(super) story_mute_override: Option<bool>,
    /// Hand-picked song versions keyed by original video ID.
    pub(super) versions: settings::Versions,
    pub(super) versions_dirty: bool,
    /// On-device playlists and saved albums for signed-out use.
    pub(super) local_library: settings::LocalLibrary,
    /// Manual song-match overrides for local audio files.
    pub(super) local_matches: settings::local_matches::LocalMatches,
    /// Selected song keys (`set_video_id ?? id`) on the current page.
    pub(super) page_selected: HashSet<String>,
    /// Anchor `(section, index)` for Shift-click range selection on the current page.
    pub(super) page_select_anchor: Option<(usize, usize)>,
    /// Bumped on subscribe or album-save changes to refresh Explore's Your artists cache.
    pub(super) artists_revision: u64,
    /// Bumped on likes or album-save changes so credited liked-song artists stay fresh.
    pub(super) songs_revision: u64,
    /// Cached artist IDs and folded names from Library's Artists and liked songs for Explore filtering.
    pub(super) library_artists_ids: HashSet<String>,
    pub(super) library_artists_names: HashSet<String>,
    pub(super) library_artists_rev: Option<(u64, u64)>,
    pub(super) liked_artist_ids: HashSet<String>,
    pub(super) liked_artist_names: HashSet<String>,
    pub(super) liked_artists_rev: Option<(u64, u64)>,
    /// Row index in `rows` for each Library section jump chip.
    pub(super) section_scroll_rows: Vec<usize>,
    /// First-letter index for fast scrollbar HUD on long sorted lists.
    pub(super) letter_index: Vec<char>,
    /// Playlist ID queued for duplicate removal confirmation in `ConfirmDedupState`.
    pub(super) dedup_pending: Option<String>,
    /// Disk cache of SponsorBlock skip segments.
    pub(super) segments: crate::sponsorblock::SegmentMemory,
    /// Active SponsorBlock segments and skip tracking for the playing track.
    pub(super) sponsor: playback::sponsorblock::SponsorState,
}

impl State {
    /// Empty but for what's given; `App::new` fills what it loads from disk over this.
    pub(super) fn new(
        settings: Settings,
        queue: Queue<Track>,
        scrobbler: account::scrobble::Scrobbler,
    ) -> Self {
        Self {
            settings,
            signed_in: false,
            brand_channel: false,
            account: 0,
            route: Route::Home,
            back: Vec::new(),
            forward: Vec::new(),
            page: Rc::new(Page::default()),
            page_generation: 0,
            sort_generation: 0,
            page_edits: HashMap::new(),
            page_loads: HashMap::new(),
            page_refreshes: HashMap::new(),
            restore_scroll: None,
            more_paused: None,
            queue,
            queue_generation: 0,
            playback: Playback::default(),
            lyrics: now_playing::lyrics::Lyrics::default(),
            sung_spans: HashMap::new(),
            sung_fetching: HashMap::new(),
            sung_local_checked: HashSet::new(),
            suggest_generation: 0,
            page_cache: HashMap::new(),
            page_access_seq: 0,
            page_stamp_seq: 0,
            song_versions: settings::SongVersionsCache::default(),
            song_versions_dirty: false,
            song_versions_looking: HashMap::new(),
            ai_label_looking: HashMap::new(),
            ai_unlabelled: LruCache::new(AI_UNLABELLED_LIMIT),
            history: settings::History::default(),
            episodes: settings::Episodes::default(),
            history_shown: None,
            history_plays: 0,
            history_cache: None,
            played: Played::default(),
            searches: settings::Searches::default(),
            smart: playback::smart_shuffle::Smart::default(),
            rating_generation: 0,
            owed_rating: None,
            deferred_rating: None,
            ratings: HashMap::new(),
            saving: None,
            song_library_generation: 0,
            song_library: None,
            artwork_accent: None,
            scrobbler,
            downloads: Downloads::default(),
            download_queue: VecDeque::new(),
            downloading: None,
            download_total: 0,
            download_page: None,
            removing_downloads: 0,
            download_failed: HashMap::new(),
            download_paused_offline: false,
            download_out_of_room: false,
            library: Vec::new(),
            library_edits: HashSet::new(),
            library_revision: 0,
            library_generation: 0,
            sleep: None,
            replay_curves: now_playing::replays::ReplayCurves::default(),
            radar_reading: false,
            radar_refreshed_at: None,
            replay: Default::default(),
            replay_periods: Vec::new(),
            home_chips: Vec::new(),
            replay_story: None,
            replay_cache: library::replay::ReplayViewCache::default(),
            story_soundtrack: None,
            story_mute_override: None,
            versions: settings::Versions::default(),
            versions_dirty: false,
            local_library: settings::LocalLibrary::default(),
            local_matches: settings::local_matches::LocalMatches::default(),
            page_selected: HashSet::new(),
            page_select_anchor: None,
            artists_revision: 0,
            songs_revision: 0,
            library_artists_ids: HashSet::new(),
            library_artists_names: HashSet::new(),
            library_artists_rev: None,
            liked_artist_ids: HashSet::new(),
            liked_artist_names: HashSet::new(),
            liked_artists_rev: None,
            section_scroll_rows: Vec::new(),
            letter_index: Vec::new(),
            dedup_pending: None,
            segments: crate::sponsorblock::SegmentMemory::default(),
            sponsor: playback::sponsorblock::SponsorState::default(),
        }
    }

    /// Whether History is the account's YouTube history rather than this PC's.
    pub(super) fn account_history(&self) -> bool {
        self.signed_in && self.settings.youtube_history
    }

    /// True while a saved-queue Replay Story soundtrack is isolated from user playback state.
    pub(super) fn is_playing_story_soundtrack(&self) -> bool {
        matches!(
            self.story_soundtrack,
            Some(playback::story::StorySoundtrack::Saved(_))
        )
    }

    // skip brand channels so plays don't land in the login's own YouTube history
    pub(super) fn reports_plays(&self) -> bool {
        self.account_history() && !self.settings.history_paused && !self.brand_channel
    }

    /// Starts the current episode or long track where it was left, unless
    /// told where to start.
    pub(super) fn resume_place(&mut self) {
        let Some(track) = self.queue.current() else {
            return;
        };
        let resume = &mut self.playback.resume;
        if let Some(place) = self.episodes.place(&track.id)
            && !matches!(resume, Some((id, _)) if *id == track.id)
        {
            *resume = Some((track.id.clone(), place));
        }
    }

    /// The current track's: its show's own, else Settings', so a show's
    /// never reaches music.
    pub(super) fn speed(&self) -> f32 {
        (self.queue.current().and_then(Track::show))
            .and_then(|show| self.episodes.speed(show))
            .unwrap_or(self.settings.speed)
    }

    /// Replaces the queue, dropping Smart Shuffle's batch for the old one.
    pub(super) fn set_queue(&mut self, tracks: Vec<Track>, start: usize, shuffle: bool) {
        // Chosen afresh, a song restored or dropped starts over.
        self.playback.reopen = None;
        self.playback.resume = None;
        self.queue.set(tracks, start, shuffle);
        self.current_chosen();
        self.queue_generation += 1;
        self.playback.autoplayed = None;
        self.playback.autoplay_tried_gen = None;
        self.playback.exhausted_autoplay_seed = None;
        self.smart.reset();
    }

    pub(super) fn next_page_stamp(&mut self, fetched_at: u64) -> PageStamp {
        cap_history(&mut self.back);
        cap_history(&mut self.forward);
        self.page_access_seq += 1;
        self.page_stamp_seq += 1;
        PageStamp {
            fetched_at,
            touched: self.page_access_seq,
            version: self.page_stamp_seq,
            first_version: self.page_stamp_seq,
        }
    }

    /// Aborts and clears all coalesced in-flight page loads and refreshes.
    pub(super) fn drop_in_flight_pages(&mut self) {
        for (_, task) in self.page_loads.drain() {
            task.abort.abort();
        }
        for (_, task) in self.page_refreshes.drain() {
            task.abort.abort();
        }
        self.page_loads.shrink_to_fit();
        self.page_refreshes.shrink_to_fit();
    }

    pub(super) fn touch_page_stamp(&mut self, route: &Route) {
        cap_history(&mut self.back);
        cap_history(&mut self.forward);
        self.page_access_seq += 1;
        let touched = self.page_access_seq;
        if let Some((_, stamp)) = self.page_cache.get_mut(route) {
            stamp.touched = touched;
        }
    }

    // Edits the cached and shown pages in place, skipping a clone when both share one Rc.
    pub(super) fn edit_page_in_place<R>(
        &mut self,
        route: &Route,
        shown: bool,
        mut edit: impl FnMut(&mut Page) -> R,
    ) -> (bool, Option<R>) {
        if let Some((cached, _)) = self.page_cache.get_mut(route) {
            if shown && Rc::ptr_eq(cached, &self.page) {
                self.page = Rc::new(Page::default());
                let result = edit(Rc::make_mut(cached));
                self.page = Rc::clone(cached);
                return (true, Some(result));
            }
            let _ = edit(Rc::make_mut(cached));
            let given = shown.then(|| edit(Rc::make_mut(&mut self.page)));
            return (true, given);
        }
        let given = shown.then(|| edit(Rc::make_mut(&mut self.page)));
        (false, given)
    }

    // Shrinks spare collection capacity and drops off-page caches when idle or hidden.
    pub(super) fn shrink_idle(&mut self, playing: bool, hidden: bool) {
        let active = self.route.clone();
        if hidden {
            self.page_cache.retain(|route, _| *route == active);
            if active != Route::History {
                self.history_cache = None;
            }
        }
        self.page_cache.shrink_to_fit();
        self.page_loads.shrink_to_fit();
        self.page_refreshes.shrink_to_fit();
        if !matches!(active, Route::Replay(_)) {
            self.replay_story = None;
        }
        // Only once hidden: after a like, Explore would page the whole library to rebuild them.
        if hidden && active != Route::Explore {
            self.library_artists_ids.clear();
            self.library_artists_ids.shrink_to_fit();
            self.library_artists_names.clear();
            self.library_artists_names.shrink_to_fit();
            self.library_artists_rev = None;
            self.liked_artist_ids.clear();
            self.liked_artist_ids.shrink_to_fit();
            self.liked_artist_names.clear();
            self.liked_artist_names.shrink_to_fit();
            self.liked_artists_rev = None;
        }
        if !playing {
            self.playback
                .prefetched
                .retain(|_, (_, at)| at.elapsed() < playback::PREFETCH_FRESH);
            self.playback.prefetched.shrink_to_fit();
        }
        self.playback.prune_refreshed_clients();
        self.back.shrink_to_fit();
        self.forward.shrink_to_fit();
        self.page_edits.shrink_to_fit();
        self.sung_spans.shrink_to_fit();
        self.sung_local_checked.shrink_to_fit();
        self.download_queue.shrink_to_fit();
        self.download_failed.shrink_to_fit();
        self.page_selected.shrink_to_fit();
    }

    /// `Playback::chosen` for the current song.
    pub(super) fn current_chosen(&mut self) {
        if let Some(track) = self.queue.current() {
            self.playback.chosen(&track.id);
        }
    }

    pub(super) fn skips_disliked(&self, track: &Track) -> bool {
        skips_disliked(&self.settings, &self.ratings, track)
    }

    pub(super) fn leaves_out(&self, track: &Track) -> bool {
        leaves_out(&self.settings, &self.ratings, track)
    }

    /// Drops tracks skipped by artist/song blocks, explicit filter or dislikes, sparing `chosen`.
    pub(super) fn filter_queue_tracks(
        &self,
        tracks: &mut Vec<Track>,
        chosen: Option<usize>,
    ) -> Option<usize> {
        let chosen = filter_tracks(
            tracks,
            chosen,
            &self.settings.blocked_artists,
            &self.settings.blocked_songs,
            self.settings.explicit_filter,
        );
        if !self.settings.skip_disliked {
            return chosen;
        }
        settings::leave_out_matching(tracks, chosen, |t| self.skips_disliked(t))
    }

    pub(super) fn download_failed_reason(&self, id: &str) -> Option<&'static str> {
        self.download_failed.get(id).map(|f| f.error.short_reason())
    }

    pub(super) fn download_failed_contains(&self, id: &str) -> bool {
        self.download_failed.contains_key(id)
    }
}

/// A song whose download failed this run.
pub(super) struct FailedDownload {
    pub(super) track: Track,
    pub(super) error: DownloadError,
    /// When it first failed, which Downloads lists them by.
    pub(super) at: Instant,
    /// Hidden from Downloads until it fails again.
    pub(super) cleared: bool,
}

/// Song ID to rating.
pub(super) type Ratings = HashMap<String, api::Rating>;

/// Disliked and set to be skipped; this session's `ratings` beat the list's.
pub(super) fn skips_disliked(settings: &Settings, ratings: &Ratings, track: &Track) -> bool {
    settings.skip_disliked
        && ratings.get(&track.id).copied().unwrap_or(track.rating) == api::Rating::Dislike
}

/// True when blocked artists, blocked songs, the explicit filter or a dislike skip `track`.
pub(super) fn leaves_out(settings: &Settings, ratings: &Ratings, track: &Track) -> bool {
    settings.blocked_artists.has(track)
        || settings.blocked_songs.has(track)
        || settings.explicit_filter.skips(track)
        || skips_disliked(settings, ratings, track)
}

/// Filters `tracks` by blocked artists, blocked songs and explicit mode, sparing `chosen`.
pub(super) fn filter_tracks(
    tracks: &mut Vec<Track>,
    chosen: Option<usize>,
    blocked_artists: &settings::Blocked,
    blocked_songs: &settings::BlockedSongs,
    explicit_filter: settings::ExplicitFilter,
) -> Option<usize> {
    let chosen = blocked_artists.leave_out(tracks, chosen);
    let chosen = blocked_songs.leave_out(tracks, chosen);
    if explicit_filter == settings::ExplicitFilter::Off {
        return chosen;
    }
    settings::leave_out_matching(tracks, chosen, |track| explicit_filter.skips(track))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dropped_song_reopens_where_it_first_stopped() {
        let mut playback = Playback {
            started: true,
            ..Playback::default()
        };
        assert_eq!(playback.reopen_try("a", 42.0), 1);
        assert_eq!(playback.play_recorded, Some(playback.generation));
        playback.started = false;
        playback.generation += 1;
        assert_eq!(playback.reopen_try("a", 0.0), 2, "the reopen failed too");
        assert_eq!(
            playback.resume,
            Some(("a".into(), 42.0)),
            "not where the stopped player is"
        );
        assert!(playback.reopening("a"));

        assert_eq!(playback.reopen_try("b", 9.0), 1, "another song starts over");
        assert!(!playback.reopening("a"));
        assert_eq!(
            playback.resume,
            Some(("a".into(), 42.0)),
            "b never sounded, so has no place to carry on from"
        );
    }

    #[test]
    fn a_dropped_song_carries_on_by_itself_once_until_it_sounds() {
        let mut playback = Playback::default();
        assert!(!playback.may_carry_on(), "nothing dropped");
        for _ in 0..4 {
            playback.reopen_try("a", 0.0);
        }
        assert!(playback.may_carry_on());
        playback.carry_on();
        assert_eq!(playback.reopen_try("a", 0.0), 1, "every try again");
        assert!(!playback.may_carry_on(), "dropped again before it sounded");
        playback.reopen = None;
        playback.reopen_try("a", 0.0);
        assert!(playback.may_carry_on(), "it sounded, so a new drop");
        playback.carry_on();
        playback.reopen_try("b", 0.0);
        assert!(playback.may_carry_on(), "another song");
    }

    #[test]
    fn a_skip_waits_for_its_radio_once() {
        let mut playback = Playback {
            extending: true,
            ..Playback::default()
        };
        playback.skip_waits = Some(playback.generation);
        assert!(!playback.skip_due(), "still on its way");
        playback.extending = false;
        assert!(playback.skip_due());
        assert!(!playback.skip_due(), "once");
        playback.skip_waits = Some(playback.generation);
        playback.generation += 1;
        assert!(!playback.skip_due(), "another song started meanwhile");
    }

    #[test]
    fn autoplays_radio_stays_until_playback_reaches_it() {
        let mut playback = Playback {
            autoplayed: Some(("seed".into(), None)),
            ..Playback::default()
        };
        playback.reach(Some(9));
        assert!(playback.autoplayed.is_some(), "on its way");
        playback.autoplayed = Some(("seed".into(), Some(5..8)));
        playback.reach(Some(2));
        assert!(
            playback.autoplayed.is_some(),
            "Previous, then Next to the seed"
        );
        playback.reach(Some(9));
        assert!(
            playback.autoplayed.is_none(),
            "past it, as a pick put in since"
        );
    }

    #[test]
    fn the_song_moved_on_from_stays_for_previous() {
        let mut playback = Playback::default();
        let stream = ResolvedStream::default();
        playback.set_playing("a".into(), stream.clone(), Instant::now());
        playback.set_playing("a".into(), stream.clone(), Instant::now());
        assert!(!playback.has_prefetched("a"), "a replay sets none aside");
        playback.set_playing("b".into(), stream, Instant::now());
        assert!(playback.has_prefetched("a"));
        assert!(!playback.has_prefetched("b"));
    }

    #[test]
    fn first_bytes_stay_with_the_newest_and_the_one_spared() {
        let mut playback = Playback::default();
        let warmed = || {
            let stream = ResolvedStream::default();
            stream.head.set(vec![1]).unwrap();
            stream
        };
        let head = |p: &Playback, id: &str| p.prefetched[id].0.head.get().is_some();
        playback.store_prefetched("next".into(), warmed(), None);
        playback.store_prefetched("hovered".into(), warmed(), Some("next"));
        assert!(head(&playback, "next") && head(&playback, "hovered"));
        playback.store_prefetched("other".into(), warmed(), None);
        assert!(!head(&playback, "next") && !head(&playback, "hovered"));
        for i in 0..PREFETCH_LIMIT {
            playback.store_prefetched(i.to_string(), warmed(), None);
        }
        assert_eq!(playback.prefetched.len(), PREFETCH_LIMIT, "the oldest go");
        assert!(head(&playback, &(PREFETCH_LIMIT - 1).to_string()));
    }

    #[test]
    fn set_playing_and_unqueue_enforce_prefetch_limit_and_strip_head() {
        let mut playback = Playback::default();
        let warmed = || {
            let stream = ResolvedStream::default();
            stream.head.set(vec![1, 2, 3]).unwrap();
            stream
        };
        for i in 0..(PREFETCH_LIMIT + 5) {
            playback.set_playing(format!("p{i}"), warmed(), Instant::now());
        }
        assert!(playback.prefetched.len() <= PREFETCH_LIMIT);
        assert!(
            playback
                .prefetched
                .values()
                .all(|(s, _)| s.head.get().is_none())
        );
        playback.queued = Some(("q1".into(), warmed(), Instant::now()));
        playback.unqueue();
        assert_eq!(playback.prefetched.len(), PREFETCH_LIMIT);
        assert!(playback.prefetched["q1"].0.head.get().is_none());
    }

    #[test]
    fn nav_history_caps_at_64_dropping_oldest() {
        let mut stack: Vec<HistoryEntry> = (0..(NAV_HISTORY_LIMIT + 10))
            .map(|i| HistoryEntry {
                route: Route::Playlist(format!("p{i}")),
                scroll: i as f32,
            })
            .collect();
        cap_history(&mut stack);
        assert_eq!(stack.len(), NAV_HISTORY_LIMIT);
        assert_eq!(stack[0].scroll, 10.0);
        assert_eq!(stack.last().unwrap().scroll, (NAV_HISTORY_LIMIT + 9) as f32);
    }

    #[test]
    fn played_caps_at_limit_and_evicts_oldest() {
        let mut played = Played::default();
        for i in 0..PLAYED_LIMIT {
            played.record(&format!("t{i}"));
        }
        // Re-recording an existing ID does not evict anything.
        played.record("t0");
        assert!(played.contains("t0"));
        played.record("newest");
        assert!(!played.contains("t0"), "oldest evicted past limit");
        assert!(played.contains("t1"));
        assert!(played.contains("newest"));
    }

    #[test]
    fn filters_blocked_artists_songs_and_explicit_sparing_chosen() {
        let artist_a = api::ArtistRef {
            id: Some("UC1".into()),
            name: "Blocked Band".into(),
        };
        let make = |id: &str, artists: Vec<api::ArtistRef>, explicit: bool| Track {
            id: id.into(),
            title: id.into(),
            artists,
            explicit,
            ..Default::default()
        };
        let t_artist = make("a", vec![artist_a.clone()], false);
        let t_song = make("b", vec![], false);
        let t_explicit = make("c", vec![], true);
        let t_clean = make("d", vec![], false);

        let blocked_artists: settings::Blocked = [artist_a].into_iter().collect();
        let mut blocked_songs = settings::BlockedSongs::default();
        blocked_songs.block(&t_song);

        // No chosen track: all three filtered items drop under Skip or Hide.
        let mut list = vec![
            t_artist.clone(),
            t_song.clone(),
            t_explicit.clone(),
            t_clean.clone(),
        ];
        let idx = filter_tracks(
            &mut list,
            None,
            &blocked_artists,
            &blocked_songs,
            settings::ExplicitFilter::Skip,
        );
        assert_eq!(idx, None);
        assert_eq!(
            list.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["d"]
        );

        // ExplicitFilter::Off keeps explicit songs while still blocking artists & songs.
        let mut list = vec![
            t_artist.clone(),
            t_song.clone(),
            t_explicit.clone(),
            t_clean.clone(),
        ];
        filter_tracks(
            &mut list,
            None,
            &blocked_artists,
            &blocked_songs,
            settings::ExplicitFilter::Off,
        );
        assert_eq!(
            list.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["c", "d"]
        );

        // Explicitly chosen track is spared even when blocked or explicit, with adjusted index.
        let mut list = vec![t_artist, t_song, t_clean, t_explicit];
        let idx = filter_tracks(
            &mut list,
            Some(3),
            &blocked_artists,
            &blocked_songs,
            settings::ExplicitFilter::Hide,
        );
        assert_eq!(idx, Some(1));
        assert_eq!(
            list.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["d", "c"]
        );
    }

    #[test]
    fn alloc_item_id_increments_monotonically_from_one() {
        let mut playback = Playback::default();
        assert_eq!(playback.playing_item_id, 0);
        assert_eq!(playback.queued_item_id, None);
        assert!(!playback.playing_from_memory_copy);
        assert!(playback.refreshed_clients.lock().unwrap().is_empty());

        assert_eq!(playback.alloc_item_id(), 1);
        assert_eq!(playback.alloc_item_id(), 2);
        assert_eq!(playback.alloc_item_id(), 3);

        // wrapping skips 0 since 0 marks an unset item ID
        playback.next_item_id = u64::MAX;
        assert_eq!(playback.alloc_item_id(), 1);
    }

    #[test]
    fn prune_refreshed_clients_retains_only_active_and_queued_ids() {
        let mut playback = Playback::default();
        let insert_many = |p: &Playback, entries: &[(u64, Option<&'static str>)]| {
            let mut map = p.refreshed_clients.lock().unwrap();
            map.clear();
            for &(id, client) in entries {
                map.insert(id, client);
            }
        };

        playback.playing_item_id = 2;
        playback.queued_item_id = Some(4);
        insert_many(
            &playback,
            &[
                (0, Some("ANDROID")),
                (1, Some("IOS")),
                (2, Some("WEB_REMIX")),
                (3, None),
                (4, None),
                (5, Some("TV")),
            ],
        );
        playback.prune_refreshed_clients();
        {
            let map = playback.refreshed_clients.lock().unwrap();
            assert!(map.len() <= 2);
            assert_eq!(map.len(), 2);
            assert_eq!(map.get(&2), Some(&Some("WEB_REMIX")));
            assert_eq!(map.get(&4), Some(&None));
        }

        // dropping queued_item_id keeps only the playing item
        playback.queued_item_id = None;
        insert_many(&playback, &[(0, Some("A")), (2, Some("B")), (4, Some("C"))]);
        playback.prune_refreshed_clients();
        {
            let map = playback.refreshed_clients.lock().unwrap();
            assert_eq!(map.len(), 1);
            assert_eq!(map.get(&2), Some(&Some("B")));
        }

        // unset playing_item_id (0) never retains key 0
        playback.playing_item_id = 0;
        playback.queued_item_id = None;
        insert_many(&playback, &[(0, Some("A")), (2, Some("B"))]);
        playback.prune_refreshed_clients();
        assert!(playback.refreshed_clients.lock().unwrap().is_empty());

        // queued item survives on its own even if playing_item_id is unset
        playback.queued_item_id = Some(7);
        insert_many(
            &playback,
            &[(0, Some("A")), (7, Some("WEB_CREATOR")), (8, None)],
        );
        playback.prune_refreshed_clients();
        {
            let map = playback.refreshed_clients.lock().unwrap();
            assert_eq!(map.len(), 1);
            assert_eq!(map.get(&7), Some(&Some("WEB_CREATOR")));
        }
    }

    #[test]
    fn forget_queued_and_unqueue_clear_queued_item_id_and_prune() {
        let mut playback = Playback::default();
        let playing_id = playback.alloc_item_id();
        let queued_id = playback.alloc_item_id();
        let stale_id = playback.alloc_item_id();
        playback.playing_item_id = playing_id;
        playback.queued_item_id = Some(queued_id);
        playback.queued = Some(("q1".into(), ResolvedStream::default(), Instant::now()));
        playback.queued_failed = true;
        playback.queue_tried = Some("q1".into());
        {
            let mut map = playback.refreshed_clients.lock().unwrap();
            map.insert(playing_id, Some("ANDROID"));
            map.insert(queued_id, Some("WEB_REMIX"));
            map.insert(stale_id, None);
        }

        playback.forget_queued();
        assert!(playback.queued.is_none());
        assert_eq!(playback.queued_item_id, None);
        assert!(!playback.queued_failed);
        assert!(playback.queue_tried.is_none());
        {
            let map = playback.refreshed_clients.lock().unwrap();
            assert_eq!(map.len(), 1);
            assert_eq!(map.get(&playing_id), Some(&Some("ANDROID")));
        }

        let next_queued_id = playback.alloc_item_id();
        playback.queued_item_id = Some(next_queued_id);
        playback.queued = Some(("q2".into(), ResolvedStream::default(), Instant::now()));
        {
            let mut map = playback.refreshed_clients.lock().unwrap();
            map.insert(next_queued_id, Some("IOS"));
            map.insert(stale_id, Some("TV"));
        }

        playback.unqueue();
        assert!(playback.queued.is_none());
        assert_eq!(playback.queued_item_id, None);
        assert!(playback.has_prefetched("q2"));
        {
            let map = playback.refreshed_clients.lock().unwrap();
            assert_eq!(map.len(), 1);
            assert_eq!(map.get(&playing_id), Some(&Some("ANDROID")));
        }
    }

    fn test_state() -> State {
        State::new(
            Settings::default(),
            Queue::with_seed(1),
            account::scrobble::Scrobbler::default(),
        )
    }

    #[test]
    fn brand_channel_keeps_account_history_but_skips_reporting_plays() {
        let mut state = test_state();
        state.settings.youtube_history = true;
        state.settings.history_paused = false;

        // signed-out state never uses account history or reports plays
        assert!(!state.account_history());
        assert!(!state.reports_plays());

        // signed-in own channel views history and reports plays
        state.signed_in = true;
        assert!(state.account_history());
        assert!(state.reports_plays());

        // brand channel still views its own YouTube history without sending play pings
        state.brand_channel = true;
        assert!(state.account_history());
        assert!(!state.reports_plays());

        // paused history stops play reports on both own and brand channels
        state.brand_channel = false;
        state.settings.history_paused = true;
        assert!(state.account_history());
        assert!(!state.reports_plays());

        // turning YouTube history off disables both viewing and reporting
        state.settings.youtube_history = false;
        state.settings.history_paused = false;
        assert!(!state.account_history());
        assert!(!state.reports_plays());
    }
}
