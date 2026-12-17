//! Session LRU caches and in-flight request coalescing for InnerTube calls.

use std::{
    collections::HashMap,
    future::Future,
    hash::Hash,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::sync::watch;

use super::{
    Credit, Lyrics, Markers, Page, Rating, Result, SearchKind, Section, Track,
    innertube::Error as TubeError,
    lyrics::AndroidLyricsOutcome,
    pages::{Charts, Details, Genre, TabIds},
};
use crate::lru::LruCache;

const LYRICS_BROWSE_LIMIT: usize = 256;
const LYRICS_BROWSE_IDLE_KEEP: usize = 64;
/// Related only opens for the song playing, so few are worth keeping.
const RELATED_BROWSE_LIMIT: usize = 64;
const RELATED_BROWSE_IDLE_KEEP: usize = 16;
const RELATED_LIMIT: usize = 8;
const TIMED_LYRICS_LIMIT: usize = 8;
const TIMED_LYRICS_IDLE_KEEP: usize = 2;
const CREDITS_LIMIT: usize = 64;
const SUGGESTIONS_LIMIT: usize = 64;
const SEARCH_SHELVES_LIMIT: usize = 25;
const SEARCH_SHELF_TTL: Duration = Duration::from_secs(5 * 60);
const CHARTS_LIMIT: usize = 4;
const CHARTS_TTL: Duration = Duration::from_secs(5 * 60);
const AI_TAGS_LIMIT: usize = 256;
const AI_TAGS_IDLE_KEEP: usize = 64;
const CAPTIONS_LIMIT: usize = 16;
const CAPTIONS_TTL: Duration = Duration::from_secs(120);
const DURATIONS_LIMIT: usize = 256;
const DURATIONS_IDLE_KEEP: usize = 64;
const ARTIST_THUMBNAILS_LIMIT: usize = 256;
const ARTIST_THUMBNAILS_IDLE_KEEP: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SearchShelfKey {
    query: String,
    kind: Option<SearchKind>,
    hl: String,
    gl: String,
}

fn normalise_query(query: &str) -> String {
    query.trim().to_lowercase()
}

/// Deduplicates concurrent async lookups by key; if the leader is cancelled, followers retry.
struct Coalescer<K, V> {
    inflight: Mutex<HashMap<K, watch::Receiver<Option<V>>>>,
}

impl<K, V> Coalescer<K, V>
where
    K: Eq + Hash + Clone,
    V: Clone,
{
    fn new() -> Self {
        Self {
            inflight: Mutex::new(HashMap::new()),
        }
    }

    /// Joins an already-running fetch without starting a new one.
    async fn join_existing(&self, key: &K) -> Option<V> {
        let mut rx = {
            let map = self.inflight.lock().unwrap_or_else(PoisonError::into_inner);
            map.get(key).cloned()?
        };
        rx.wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|val| (*val).clone())
    }

    async fn run<F, Fut>(&self, key: K, mut fetch: F) -> V
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = V>,
    {
        loop {
            enum Role<V> {
                Leader(watch::Sender<Option<V>>),
                Follower(watch::Receiver<Option<V>>),
            }
            let role = {
                let mut map = self.inflight.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(rx) = map.get(&key) {
                    Role::Follower(rx.clone())
                } else {
                    let (tx, rx) = watch::channel(None);
                    map.insert(key.clone(), rx);
                    Role::Leader(tx)
                }
            };
            match role {
                Role::Follower(mut rx) => {
                    if let Ok(val) = rx.wait_for(Option::is_some).await
                        && let Some(result) = (*val).clone()
                    {
                        return result;
                    }
                    // Leader dropped before sending; loop to elect a new one.
                }
                Role::Leader(tx) => {
                    // Declared after `tx` so on cancel or panic the map entry leaves first,
                    // before `tx` drops and wakes waiting followers.
                    struct RemoveOnDrop<'a, K: Eq + Hash, V> {
                        map: &'a Mutex<HashMap<K, watch::Receiver<Option<V>>>>,
                        key: Option<K>,
                    }
                    impl<K: Eq + Hash, V> Drop for RemoveOnDrop<'_, K, V> {
                        fn drop(&mut self) {
                            if let Some(key) = self.key.take() {
                                self.map
                                    .lock()
                                    .unwrap_or_else(PoisonError::into_inner)
                                    .remove(&key);
                            }
                        }
                    }
                    let mut guard = RemoveOnDrop {
                        map: &self.inflight,
                        key: Some(key.clone()),
                    };
                    let result = fetch().await;
                    if let Some(k) = guard.key.take() {
                        self.inflight
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .remove(&k);
                    }
                    let _ = tx.send(Some(result.clone()));
                    return result;
                }
            }
        }
    }

    fn shrink_to_fit(&self) {
        self.inflight
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .shrink_to_fit();
    }
}

fn trim_lru<K: Eq + Hash + Clone, V>(cache: &Mutex<LruCache<K, V>>, keep: usize) {
    let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
    let drop_count = guard.len().saturating_sub(keep);
    if drop_count > 0 {
        let mut dropped = 0;
        guard.retain(|_, _| {
            if dropped < drop_count {
                dropped += 1;
                false
            } else {
                true
            }
        });
    }
    guard.shrink_to_fit();
}

/// Rating plus the tabs' browse IDs (`None` = no tabs).
pub(super) type RatingResult = (Rating, Option<TabIds>);
type RadioInflight = Coalescer<(u64, String, String, String), Result<(Vec<Track>, Option<TabIds>)>>;
type PlaylistRadioInflight = Coalescer<(u64, bool, String, String, String), Result<Vec<Track>>>;
type PlainLyricsInflight = Coalescer<(u64, String), Result<Option<(String, String)>>>;
type MoodsInflight = Coalescer<(u64, String, String), Result<Arc<Vec<Genre>>>>;
type ArtistThumbInflight =
    Coalescer<(u64, String), std::result::Result<(String, Option<String>), TubeError>>;

fn cached_id(
    ids: &Mutex<LruCache<String, Option<String>>>,
    video_id: &str,
) -> Option<Option<String>> {
    ids.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(video_id)
        .cloned()
}

pub(super) struct ApiCache {
    /// Bumped on `clear()` so in-flight work from an older account or locale never pollutes caches.
    generation: AtomicU64,
    lyrics_browse_ids: Mutex<LruCache<String, Option<String>>>,
    related_browse_ids: Mutex<LruCache<String, Option<String>>>,
    related: Mutex<LruCache<(String, String, String), Vec<Section>>>,
    timed_lyrics: Mutex<LruCache<String, Option<Lyrics>>>,
    credits: Mutex<LruCache<(String, String, String), Vec<Credit>>>,
    suggestions: Mutex<LruCache<(String, String, String), Vec<String>>>,
    search_shelves: Mutex<LruCache<SearchShelfKey, (Page, Instant)>>,
    charts: Mutex<LruCache<(String, String), (Charts, Instant)>>,
    ai_tags: Mutex<LruCache<String, bool>>,
    captions: Mutex<LruCache<String, (Option<Lyrics>, Instant)>>,
    durations: Mutex<LruCache<String, u32>>,
    artist_thumbnails: Mutex<LruCache<String, Option<String>>>,
    rating_inflight: Coalescer<(u64, String), Result<RatingResult>>,
    tab_ids_inflight: Coalescer<(u64, String), Result<TabIds>>,
    android_lyrics_inflight: Coalescer<(u64, String), Result<AndroidLyricsOutcome>>,
    credits_inflight: Coalescer<(u64, String, String, String), Result<Vec<Credit>>>,
    suggestions_inflight: Coalescer<(u64, String, String, String), Option<Vec<String>>>,
    markers_inflight: Coalescer<(u64, String, bool), Result<Markers>>,
    related_inflight: Coalescer<(u64, String, String, String), Result<Vec<Section>>>,
    ai_tags_inflight: Coalescer<(u64, String), Result<bool>>,
    captions_inflight: Coalescer<(u64, String), Option<Option<Lyrics>>>,
    batches_inflight: Coalescer<(u64, bool, String, String, String), Result<String>>,
    radios_inflight: RadioInflight,
    playlist_radios_inflight: PlaylistRadioInflight,
    lengths_inflight: Coalescer<(u64, String), Result<Details>>,
    plain_lyrics_inflight: PlainLyricsInflight,
    moods_inflight: MoodsInflight,
    charts_inflight: Coalescer<(u64, String, String), Result<Charts>>,
    search_shelves_inflight: Coalescer<(u64, SearchShelfKey), Result<Page>>,
    artist_thumbnails_inflight: ArtistThumbInflight,
}

impl ApiCache {
    pub fn new() -> Self {
        Self {
            generation: AtomicU64::new(0),
            lyrics_browse_ids: Mutex::new(LruCache::new(LYRICS_BROWSE_LIMIT)),
            related_browse_ids: Mutex::new(LruCache::new(RELATED_BROWSE_LIMIT)),
            related: Mutex::new(LruCache::new(RELATED_LIMIT)),
            timed_lyrics: Mutex::new(LruCache::new(TIMED_LYRICS_LIMIT)),
            credits: Mutex::new(LruCache::new(CREDITS_LIMIT)),
            suggestions: Mutex::new(LruCache::new(SUGGESTIONS_LIMIT)),
            search_shelves: Mutex::new(LruCache::new(SEARCH_SHELVES_LIMIT)),
            charts: Mutex::new(LruCache::new(CHARTS_LIMIT)),
            ai_tags: Mutex::new(LruCache::new(AI_TAGS_LIMIT)),
            captions: Mutex::new(LruCache::new(CAPTIONS_LIMIT)),
            durations: Mutex::new(LruCache::new(DURATIONS_LIMIT)),
            artist_thumbnails: Mutex::new(LruCache::new(ARTIST_THUMBNAILS_LIMIT)),
            rating_inflight: Coalescer::new(),
            tab_ids_inflight: Coalescer::new(),
            android_lyrics_inflight: Coalescer::new(),
            credits_inflight: Coalescer::new(),
            suggestions_inflight: Coalescer::new(),
            markers_inflight: Coalescer::new(),
            related_inflight: Coalescer::new(),
            ai_tags_inflight: Coalescer::new(),
            captions_inflight: Coalescer::new(),
            batches_inflight: Coalescer::new(),
            radios_inflight: Coalescer::new(),
            playlist_radios_inflight: Coalescer::new(),
            lengths_inflight: Coalescer::new(),
            plain_lyrics_inflight: Coalescer::new(),
            moods_inflight: Coalescer::new(),
            charts_inflight: Coalescer::new(),
            search_shelves_inflight: Coalescer::new(),
            artist_thumbnails_inflight: Coalescer::new(),
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Clears all session caches and invalidates in-flight coalescing keys.
    pub fn clear(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.lyrics_browse_ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.related_browse_ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.related
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.timed_lyrics
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.credits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.suggestions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.search_shelves
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.charts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.ai_tags
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.captions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.durations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.artist_thumbnails
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// Drops cold session caches on idle and trims the rest to keep background RAM low.
    pub(crate) fn trim_idle(&self) {
        let mut shelves = self
            .search_shelves
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        shelves.clear();
        shelves.shrink_to_fit();
        drop(shelves);

        let mut suggestions = self
            .suggestions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        suggestions.clear();
        suggestions.shrink_to_fit();
        drop(suggestions);

        let mut credits = self.credits.lock().unwrap_or_else(PoisonError::into_inner);
        credits.clear();
        credits.shrink_to_fit();
        drop(credits);

        let mut related = self.related.lock().unwrap_or_else(PoisonError::into_inner);
        related.clear();
        related.shrink_to_fit();
        drop(related);

        let mut charts = self.charts.lock().unwrap_or_else(PoisonError::into_inner);
        charts.clear();
        charts.shrink_to_fit();
        drop(charts);

        let mut captions = self.captions.lock().unwrap_or_else(PoisonError::into_inner);
        captions.clear();
        captions.shrink_to_fit();
        drop(captions);

        trim_lru(&self.lyrics_browse_ids, LYRICS_BROWSE_IDLE_KEEP);
        trim_lru(&self.related_browse_ids, RELATED_BROWSE_IDLE_KEEP);
        trim_lru(&self.timed_lyrics, TIMED_LYRICS_IDLE_KEEP);
        trim_lru(&self.ai_tags, AI_TAGS_IDLE_KEEP);
        trim_lru(&self.durations, DURATIONS_IDLE_KEEP);
        trim_lru(&self.artist_thumbnails, ARTIST_THUMBNAILS_IDLE_KEEP);
        self.rating_inflight.shrink_to_fit();
        self.tab_ids_inflight.shrink_to_fit();
        self.android_lyrics_inflight.shrink_to_fit();
        self.credits_inflight.shrink_to_fit();
        self.suggestions_inflight.shrink_to_fit();
        self.markers_inflight.shrink_to_fit();
        self.related_inflight.shrink_to_fit();
        self.ai_tags_inflight.shrink_to_fit();
        self.captions_inflight.shrink_to_fit();
        self.batches_inflight.shrink_to_fit();
        self.radios_inflight.shrink_to_fit();
        self.playlist_radios_inflight.shrink_to_fit();
        self.lengths_inflight.shrink_to_fit();
        self.plain_lyrics_inflight.shrink_to_fit();
        self.moods_inflight.shrink_to_fit();
        self.charts_inflight.shrink_to_fit();
        self.search_shelves_inflight.shrink_to_fit();
        self.artist_thumbnails_inflight.shrink_to_fit();
    }

    /// Cached Lyrics tab browse ID: `None` = uncached, `Some(None)` = confirmed unavailable.
    pub fn lyrics_browse_id(&self, video_id: &str) -> Option<Option<String>> {
        cached_id(&self.lyrics_browse_ids, video_id)
    }

    pub fn store_lyrics_browse_id(
        &self,
        video_id: &str,
        browse_id: Option<String>,
        expected_gen: u64,
    ) {
        self.store_id(&self.lyrics_browse_ids, video_id, browse_id, expected_gen);
    }

    /// Cached Related tab browse ID, as `lyrics_browse_id`.
    pub fn related_browse_id(&self, video_id: &str) -> Option<Option<String>> {
        cached_id(&self.related_browse_ids, video_id)
    }

    pub fn store_tab_ids(&self, video_id: &str, (lyrics, related): TabIds, expected_gen: u64) {
        self.store_lyrics_browse_id(video_id, lyrics, expected_gen);
        self.store_id(&self.related_browse_ids, video_id, related, expected_gen);
    }

    fn store_id(
        &self,
        ids: &Mutex<LruCache<String, Option<String>>>,
        video_id: &str,
        browse_id: Option<String>,
        expected_gen: u64,
    ) {
        if self.generation() != expected_gen {
            return;
        }
        ids.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set(video_id.to_owned(), browse_id);
    }

    /// Cached YouTube lyrics by browse ID: `None` = uncached, `Some(None)` = confirmed unavailable.
    pub fn timed_lyrics(&self, browse_id: &str) -> Option<Option<Lyrics>> {
        self.timed_lyrics
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(browse_id)
            .cloned()
    }

    pub fn store_timed_lyrics(&self, browse_id: &str, lyrics: Option<Lyrics>, expected_gen: u64) {
        if self.generation() != expected_gen {
            return;
        }
        self.timed_lyrics
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set(browse_id.to_owned(), lyrics);
    }

    pub fn credits(&self, hl: &str, gl: &str, video_id: &str) -> Option<Vec<Credit>> {
        let key = (hl.to_owned(), gl.to_owned(), video_id.to_owned());
        self.credits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
            .cloned()
    }

    fn store_credits(
        &self,
        hl: &str,
        gl: &str,
        video_id: &str,
        credits: Vec<Credit>,
        expected_gen: u64,
    ) {
        if self.generation() != expected_gen {
            return;
        }
        self.credits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set((hl.to_owned(), gl.to_owned(), video_id.to_owned()), credits);
    }

    pub fn suggestions(&self, hl: &str, gl: &str, query: &str) -> Option<Vec<String>> {
        let key = (hl.to_owned(), gl.to_owned(), normalise_query(query));
        self.suggestions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
            .cloned()
    }

    fn store_suggestions(
        &self,
        hl: &str,
        gl: &str,
        query: &str,
        items: Vec<String>,
        expected_gen: u64,
    ) {
        if items.is_empty() || self.generation() != expected_gen {
            return;
        }
        let key = (hl.to_owned(), gl.to_owned(), normalise_query(query));
        self.suggestions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set(key, items);
    }

    pub fn search_shelf(
        &self,
        query: &str,
        kind: Option<SearchKind>,
        hl: &str,
        gl: &str,
    ) -> Option<Page> {
        self.search_shelf_at(query, kind, hl, gl, Instant::now())
    }

    fn search_shelf_at(
        &self,
        query: &str,
        kind: Option<SearchKind>,
        hl: &str,
        gl: &str,
        now: Instant,
    ) -> Option<Page> {
        let key = SearchShelfKey {
            query: normalise_query(query),
            kind,
            hl: hl.to_owned(),
            gl: gl.to_owned(),
        };
        let mut cache = self
            .search_shelves
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let expired = match cache.get(&key) {
            Some((page, stored_at))
                if now.saturating_duration_since(*stored_at) < SEARCH_SHELF_TTL =>
            {
                return Some(page.clone());
            }
            Some(_) => true,
            None => false,
        };
        if expired {
            cache.remove(&key);
        }
        None
    }

    pub fn store_search_shelf(
        &self,
        query: &str,
        kind: Option<SearchKind>,
        hl: &str,
        gl: &str,
        page: Page,
        expected_gen: u64,
    ) {
        self.store_search_shelf_at(query, kind, hl, gl, page, expected_gen, Instant::now());
    }

    #[allow(clippy::too_many_arguments)]
    fn store_search_shelf_at(
        &self,
        query: &str,
        kind: Option<SearchKind>,
        hl: &str,
        gl: &str,
        page: Page,
        expected_gen: u64,
        now: Instant,
    ) {
        if self.generation() != expected_gen {
            return;
        }
        let key = SearchShelfKey {
            query: normalise_query(query),
            kind,
            hl: hl.to_owned(),
            gl: gl.to_owned(),
        };
        let mut cache = self
            .search_shelves
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        cache.retain(|_, (_, stored_at)| {
            now.saturating_duration_since(*stored_at) < SEARCH_SHELF_TTL
        });
        cache.set(key, (page, now));
    }

    pub fn remember_durations(&self, tracks: &[Track]) {
        let mut cache = self
            .durations
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for track in tracks {
            if let Some(secs) = track.duration.filter(|&d| d > 0) {
                cache.set(track.id.clone(), secs);
            }
        }
    }

    pub fn duration(&self, video_id: &str) -> Option<u32> {
        self.durations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(video_id)
            .copied()
    }

    /// Cached artist portrait: `None` = uncached, `Some(None)` = confirmed missing.
    pub fn artist_thumbnail(&self, id: &str) -> Option<Option<String>> {
        self.artist_thumbnails
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    pub fn store_artist_thumbnail(&self, id: &str, url: Option<String>, expected_gen: u64) {
        if self.generation() != expected_gen {
            return;
        }
        self.artist_thumbnails
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set(id.to_owned(), url);
    }

    fn charts_at(&self, hl: &str, gl: &str, now: Instant) -> Option<Charts> {
        let key = (hl.to_owned(), gl.to_owned());
        let mut cache = self.charts.lock().unwrap_or_else(PoisonError::into_inner);
        let expired = match cache.get(&key) {
            Some((charts, stored_at)) if now.saturating_duration_since(*stored_at) < CHARTS_TTL => {
                return Some(charts.clone());
            }
            Some(_) => true,
            None => false,
        };
        if expired {
            cache.remove(&key);
        }
        None
    }

    fn store_charts_at(&self, hl: &str, gl: &str, charts: Charts, expected_gen: u64, now: Instant) {
        if self.generation() != expected_gen {
            return;
        }
        let mut cache = self.charts.lock().unwrap_or_else(PoisonError::into_inner);
        cache.retain(|_, (_, stored_at)| now.saturating_duration_since(*stored_at) < CHARTS_TTL);
        cache.set((hl.to_owned(), gl.to_owned()), (charts, now));
    }

    fn captions_at(&self, video_id: &str, now: Instant) -> Option<Option<Lyrics>> {
        let mut cache = self.captions.lock().unwrap_or_else(PoisonError::into_inner);
        let expired = match cache.get(video_id) {
            Some((lyrics, stored_at))
                if now.saturating_duration_since(*stored_at) < CAPTIONS_TTL =>
            {
                return Some(lyrics.clone());
            }
            Some(_) => true,
            None => false,
        };
        if expired {
            cache.remove(video_id);
        }
        None
    }

    fn store_captions_at(
        &self,
        video_id: &str,
        lyrics: Option<Lyrics>,
        expected_gen: u64,
        now: Instant,
    ) {
        if self.generation() != expected_gen {
            return;
        }
        let mut cache = self.captions.lock().unwrap_or_else(PoisonError::into_inner);
        cache.retain(|_, (_, stored_at)| now.saturating_duration_since(*stored_at) < CAPTIONS_TTL);
        cache.set(video_id.to_owned(), (lyrics, now));
    }

    /// Coalesces `/next` (`RATING` mask) and caches harvested tab browse IDs.
    pub async fn coalesce_rating<F, Fut>(&self, video_id: &str, fetch: F) -> Result<Rating>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<RatingResult>>,
    {
        let generation = self.generation();
        let (rating, tabs) = self
            .rating_inflight
            .run((generation, video_id.to_owned()), fetch)
            .await?;
        if let Some(tabs) = tabs {
            self.store_tab_ids(video_id, tabs, generation);
        }
        Ok(rating)
    }

    /// Waits on an already-running `rating` request to reuse its harvested tab browse IDs.
    pub async fn join_rating_tab_ids(&self, video_id: &str) -> Option<TabIds> {
        let generation = self.generation();
        match self
            .rating_inflight
            .join_existing(&(generation, video_id.to_owned()))
            .await
        {
            Some(Ok((_, Some(tabs)))) => {
                self.store_tab_ids(video_id, tabs.clone(), generation);
                Some(tabs)
            }
            _ => None,
        }
    }

    /// Coalesces `/next` (`LYRICS_NEXT` mask) for the same video ID and caches confirmed answers.
    pub async fn coalesce_tab_ids<F, Fut>(&self, video_id: &str, fetch: F) -> Result<TabIds>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<TabIds>>,
    {
        let generation = self.generation();
        let tabs = self
            .tab_ids_inflight
            .run((generation, video_id.to_owned()), fetch)
            .await?;
        self.store_tab_ids(video_id, tabs.clone(), generation);
        Ok(tabs)
    }

    /// Coalesces `ANDROID_MUSIC /browse` across the lyrics panel and Automix `sung()`.
    pub async fn coalesce_android_lyrics<F, Fut>(
        &self,
        browse_id: &str,
        fetch: F,
    ) -> Result<AndroidLyricsOutcome>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<AndroidLyricsOutcome>>,
    {
        let generation = self.generation();
        let outcome = self
            .android_lyrics_inflight
            .run((generation, browse_id.to_owned()), fetch)
            .await?;
        if let AndroidLyricsOutcome::Resolved(ref lyrics) = outcome {
            self.store_timed_lyrics(browse_id, lyrics.as_deref().cloned(), generation);
        }
        Ok(outcome)
    }

    /// Coalesces `MPTC` credits lookups and caches successful answers (including empty 404s).
    pub async fn coalesce_credits<F, Fut>(
        &self,
        hl: &str,
        gl: &str,
        video_id: &str,
        fetch: F,
    ) -> Result<Vec<Credit>>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<Vec<Credit>>>,
    {
        let generation = self.generation();
        let list = self
            .credits_inflight
            .run(
                (
                    generation,
                    hl.to_owned(),
                    gl.to_owned(),
                    video_id.to_owned(),
                ),
                fetch,
            )
            .await?;
        self.store_credits(hl, gl, video_id, list.clone(), generation);
        Ok(list)
    }

    /// Coalesces autocomplete suggestion requests and caches non-empty, non-failed replies.
    pub async fn coalesce_suggestions<F, Fut>(
        &self,
        hl: &str,
        gl: &str,
        query: &str,
        fetch: F,
    ) -> Vec<String>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Option<Vec<String>>>,
    {
        let generation = self.generation();
        let key = (
            generation,
            hl.to_owned(),
            gl.to_owned(),
            normalise_query(query),
        );
        let Some(items) = self.suggestions_inflight.run(key, fetch).await else {
            return Vec::new();
        };
        self.store_suggestions(hl, gl, query, items.clone(), generation);
        items
    }

    /// Coalesces concurrent `WEB /next` replay/chapter lookups for the same track.
    pub async fn coalesce_markers<F, Fut>(
        &self,
        video_id: &str,
        include_chapters: bool,
        fetch: F,
    ) -> Result<Markers>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<Markers>>,
    {
        let generation = self.generation();
        self.markers_inflight
            .run((generation, video_id.to_owned(), include_chapters), fetch)
            .await
    }

    /// Coalesces and caches Related tab sections per locale and browse ID.
    pub async fn coalesce_related<F, Fut>(
        &self,
        hl: &str,
        gl: &str,
        related_id: &str,
        fetch: F,
    ) -> Result<Vec<Section>>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<Vec<Section>>>,
    {
        let key = (hl.to_owned(), gl.to_owned(), related_id.to_owned());
        if let Some(cached) = self
            .related
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
            .cloned()
        {
            return Ok(cached);
        }
        let generation = self.generation();
        let sections = self
            .related_inflight
            .run(
                (generation, key.0.clone(), key.1.clone(), key.2.clone()),
                fetch,
            )
            .await?;
        if self.generation() == generation {
            self.related
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .set(key, sections.clone());
        }
        Ok(sections)
    }

    /// Coalesces and caches YouTube's AI-label check per video ID.
    pub async fn coalesce_ai_tag<F, Fut>(&self, video_id: &str, fetch: F) -> Result<bool>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<bool>>,
    {
        if let Some(&cached) = self
            .ai_tags
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(video_id)
        {
            return Ok(cached);
        }
        let generation = self.generation();
        let labelled = self
            .ai_tags_inflight
            .run((generation, video_id.to_owned()), fetch)
            .await?;
        if self.generation() == generation {
            self.ai_tags
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .set(video_id.to_owned(), labelled);
        }
        Ok(labelled)
    }

    /// Coalesces and caches confirmed caption lookups for 120 s per video ID.
    pub async fn coalesce_captions<F, Fut>(
        &self,
        video_id: &str,
        fetch: F,
    ) -> Option<Option<Lyrics>>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Option<Option<Lyrics>>>,
    {
        if let Some(cached) = self.captions_at(video_id, Instant::now()) {
            return Some(cached);
        }
        let generation = self.generation();
        let lyrics = self
            .captions_inflight
            .run((generation, video_id.to_owned()), fetch)
            .await;
        if let Some(ref confirmed) = lyrics {
            self.store_captions_at(video_id, confirmed.clone(), generation, Instant::now());
        }
        lyrics
    }

    /// Coalesces playlist continuation fetches sharing a token and locale.
    pub async fn coalesce_batch<F, Fut>(
        &self,
        signed_in: bool,
        hl: &str,
        gl: &str,
        token: &str,
        fetch: F,
    ) -> Result<String>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<String>>,
    {
        let generation = self.generation();
        self.batches_inflight
            .run(
                (
                    generation,
                    signed_in,
                    hl.to_owned(),
                    gl.to_owned(),
                    token.to_owned(),
                ),
                fetch,
            )
            .await
    }

    /// Coalesces track radio `/next` calls and stores harvested tab IDs and track durations.
    pub async fn coalesce_radio<F, Fut>(
        &self,
        hl: &str,
        gl: &str,
        video_id: &str,
        fetch: F,
    ) -> Result<Vec<Track>>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<(Vec<Track>, Option<TabIds>)>>,
    {
        let generation = self.generation();
        let (tracks, tabs) = self
            .radios_inflight
            .run(
                (
                    generation,
                    hl.to_owned(),
                    gl.to_owned(),
                    video_id.to_owned(),
                ),
                fetch,
            )
            .await?;
        if let Some(tabs) = tabs {
            self.store_tab_ids(video_id, tabs, generation);
        }
        self.remember_durations(&tracks);
        Ok(tracks)
    }

    /// Coalesces playlist radio `/next` calls and remembers track durations.
    pub async fn coalesce_playlist_radio<F, Fut>(
        &self,
        signed_in: bool,
        hl: &str,
        gl: &str,
        playlist_id: &str,
        fetch: F,
    ) -> Result<Vec<Track>>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<Vec<Track>>>,
    {
        let generation = self.generation();
        let tracks = self
            .playlist_radios_inflight
            .run(
                (
                    generation,
                    signed_in,
                    hl.to_owned(),
                    gl.to_owned(),
                    playlist_id.to_owned(),
                ),
                fetch,
            )
            .await?;
        self.remember_durations(&tracks);
        Ok(tracks)
    }

    /// Coalesces `/next` duration + tab ID lookups and caches harvested IDs and duration.
    pub async fn coalesce_length<F, Fut>(&self, video_id: &str, fetch: F) -> Result<Details>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<Details>>,
    {
        let generation = self.generation();
        let details = self
            .lengths_inflight
            .run((generation, video_id.to_owned()), fetch)
            .await?;
        if let Some(secs) = details.duration.filter(|&d| d > 0)
            && self.generation() == generation
        {
            self.durations
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .set(video_id.to_owned(), secs);
        }
        match details.related_id.clone() {
            related @ Some(_) => {
                self.store_tab_ids(video_id, (details.lyrics_id.clone(), related), generation);
            }
            None => self.store_lyrics_browse_id(video_id, details.lyrics_id.clone(), generation),
        }
        Ok(details)
    }

    /// Coalesces web plain-lyrics fallback lookups and caches the resolved result.
    pub async fn coalesce_plain_lyrics<F, Fut>(
        &self,
        lyrics_id: &str,
        fetch: F,
    ) -> Result<Option<(String, String)>>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<Option<(String, String)>>>,
    {
        let generation = self.generation();
        let plain = self
            .plain_lyrics_inflight
            .run((generation, lyrics_id.to_owned()), fetch)
            .await?;
        let lyrics = plain
            .as_ref()
            .map(|(body, footer)| Lyrics::plain(body, footer.clone()));
        self.store_timed_lyrics(lyrics_id, lyrics, generation);
        Ok(plain)
    }

    /// Coalesces Moods & genres fetches per locale.
    pub async fn coalesce_moods<F, Fut>(
        &self,
        hl: &str,
        gl: &str,
        fetch: F,
    ) -> Result<Arc<Vec<Genre>>>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<Arc<Vec<Genre>>>>,
    {
        let generation = self.generation();
        self.moods_inflight
            .run((generation, hl.to_owned(), gl.to_owned()), fetch)
            .await
    }

    /// Coalesces and caches Charts pages for 5 minutes per locale.
    pub async fn coalesce_charts<F, Fut>(&self, hl: &str, gl: &str, fetch: F) -> Result<Charts>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<Charts>>,
    {
        if let Some(cached) = self.charts_at(hl, gl, Instant::now()) {
            return Ok(cached);
        }
        let generation = self.generation();
        let charts = self
            .charts_inflight
            .run((generation, hl.to_owned(), gl.to_owned()), fetch)
            .await?;
        self.store_charts_at(hl, gl, charts.clone(), generation, Instant::now());
        Ok(charts)
    }

    /// Coalesces search shelf fetches and caches non-empty results.
    pub async fn coalesce_search_shelf<F, Fut>(
        &self,
        query: &str,
        kind: Option<SearchKind>,
        hl: &str,
        gl: &str,
        fetch: F,
    ) -> Result<Page>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<Page>>,
    {
        let generation = self.generation();
        let key = SearchShelfKey {
            query: normalise_query(query),
            kind,
            hl: hl.to_owned(),
            gl: gl.to_owned(),
        };
        let page = self
            .search_shelves_inflight
            .run((generation, key), fetch)
            .await?;
        if !page.sections.is_empty() {
            self.store_search_shelf(query, kind, hl, gl, page.clone(), generation);
        }
        Ok(page)
    }

    /// Coalesces artist portrait lookups and caches confirmed results under both IDs.
    pub async fn coalesce_artist_thumbnail<F, Fut>(
        &self,
        id: &str,
        fetch: F,
    ) -> std::result::Result<(String, Option<String>), TubeError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = std::result::Result<(String, Option<String>), TubeError>>,
    {
        let generation = self.generation();
        let (canonical, thumb) = self
            .artist_thumbnails_inflight
            .run((generation, id.to_owned()), fetch)
            .await?;
        self.store_artist_thumbnail(id, thumb.clone(), generation);
        if !canonical.is_empty() && canonical != id {
            self.store_artist_thumbnail(&canonical, thumb.clone(), generation);
        }
        Ok((canonical, thumb))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use super::*;
    use crate::api::{QueueMode, Section, Track};

    fn dummy_page(id: &str) -> Page {
        Page {
            sections: vec![Section::Tracks {
                title: String::new(),
                tracks: vec![Track {
                    id: id.into(),
                    ..Track::default()
                }],
                mode: QueueMode::Radio,
                numbered: false,
            }],
            ..Page::default()
        }
    }

    #[test]
    fn caches_enforce_limits_normalise_queries_and_clear() {
        let cache = ApiCache::new();
        let g = cache.generation();

        // Lyrics browse ID distinguishes uncached (`None`) from confirmed missing (`Some(None)`).
        assert_eq!(cache.lyrics_browse_id("v1"), None);
        cache.store_lyrics_browse_id("v1", None, g);
        assert_eq!(cache.lyrics_browse_id("v1"), Some(None));
        cache.store_lyrics_browse_id("v2", Some("MPLYt_2".into()), g);
        assert_eq!(cache.lyrics_browse_id("v2"), Some(Some("MPLYt_2".into())));

        // LRU eviction at 256 for lyrics_browse_ids.
        for i in 0..LYRICS_BROWSE_LIMIT {
            cache.store_lyrics_browse_id(&format!("k{i}"), Some(format!("MPLYt_{i}")), g);
        }
        assert_eq!(cache.lyrics_browse_id("v1"), None);
        assert_eq!(cache.lyrics_browse_id("k0"), Some(Some("MPLYt_0".into())));

        // Timed lyrics caches both hits and confirmed misses.
        let lyr = Lyrics::plain("Hello", "Source: YouTube".into());
        cache.store_timed_lyrics("MPLYt_a", Some(lyr.clone()), g);
        cache.store_timed_lyrics("MPLYt_b", None, g);
        assert_eq!(cache.timed_lyrics("MPLYt_a"), Some(Some(lyr)));
        assert_eq!(cache.timed_lyrics("MPLYt_b"), Some(None));

        // Credits key includes language + region and caches empty 404 results.
        let creds = vec![Credit {
            role: "Written by".into(),
            names: vec!["Alex".into()],
        }];
        cache.store_credits("en", "US", "vid1", creds.clone(), g);
        cache.store_credits("en", "US", "vid404", Vec::new(), g);
        assert_eq!(cache.credits("en", "US", "vid1"), Some(creds));
        assert_eq!(cache.credits("en", "GB", "vid1"), None);
        assert_eq!(cache.credits("ja", "US", "vid1"), None);
        assert_eq!(cache.credits("en", "US", "vid404"), Some(Vec::new()));

        // Suggestions normalise query case and whitespace, and skip caching empty lists.
        cache.store_suggestions("en", "GB", "empty", Vec::new(), g);
        assert_eq!(cache.suggestions("en", "GB", "empty"), None);
        cache.store_suggestions("en", "GB", "  RadioHead  ", vec!["radiohead".into()], g);
        assert_eq!(
            cache.suggestions("en", "GB", "radiohead"),
            Some(vec!["radiohead".into()])
        );
        assert_eq!(cache.suggestions("en", "US", "radiohead"), None);

        // Artist thumbnails distinguish uncached from confirmed-missing.
        assert_eq!(cache.artist_thumbnail("UC1"), None);
        cache.store_artist_thumbnail("UC1", None, g);
        assert_eq!(cache.artist_thumbnail("UC1"), Some(None));
        cache.store_artist_thumbnail("UC2", Some("https://lh3.googleusercontent.com/a".into()), g);
        assert_eq!(
            cache.artist_thumbnail("UC2"),
            Some(Some("https://lh3.googleusercontent.com/a".into()))
        );

        // Remember durations skips zero and caches positive durations.
        cache.remember_durations(&[
            Track {
                id: "t1".into(),
                duration: Some(180),
                ..Track::default()
            },
            Track {
                id: "t0".into(),
                duration: Some(0),
                ..Track::default()
            },
        ]);
        assert_eq!(cache.duration("t1"), Some(180));
        assert_eq!(cache.duration("t0"), None);

        // Clear wipes everything and bumps generation so stale writes are ignored.
        cache.clear();
        assert_ne!(cache.generation(), g);
        assert_eq!(cache.lyrics_browse_id("k0"), None);
        assert_eq!(cache.timed_lyrics("MPLYt_a"), None);
        assert_eq!(cache.credits("en", "US", "vid1"), None);
        assert_eq!(cache.suggestions("en", "GB", "radiohead"), None);
        assert_eq!(cache.artist_thumbnail("UC2"), None);
        assert_eq!(cache.duration("t1"), None);

        cache.store_lyrics_browse_id("stale", Some("MPLYt_old".into()), g);
        assert_eq!(cache.lyrics_browse_id("stale"), None);
    }

    #[test]
    fn search_shelves_honour_five_minute_ttl_and_normalisation() {
        let cache = ApiCache::new();
        let g = cache.generation();
        let start = Instant::now();
        cache.store_search_shelf_at(
            "  Aespa ",
            Some(SearchKind::Songs),
            "en",
            "",
            dummy_page("s1"),
            g,
            start,
        );
        assert!(
            cache
                .search_shelf_at(
                    "aespa",
                    Some(SearchKind::Songs),
                    "en",
                    "",
                    start + SEARCH_SHELF_TTL - Duration::from_secs(1)
                )
                .is_some()
        );
        assert!(
            cache
                .search_shelf_at("aespa", Some(SearchKind::Albums), "en", "", start)
                .is_none()
        );
        assert!(
            cache
                .search_shelf_at(
                    "aespa",
                    Some(SearchKind::Songs),
                    "en",
                    "",
                    start + SEARCH_SHELF_TTL
                )
                .is_none(),
            "expired after 5 minutes"
        );

        // Storing a fresh shelf sweeps older expired entries out of the cache.
        cache.store_search_shelf_at(
            "old",
            Some(SearchKind::Songs),
            "en",
            "",
            dummy_page("s2"),
            g,
            start,
        );
        cache.store_search_shelf_at(
            "new",
            None,
            "en",
            "",
            dummy_page("s3"),
            g,
            start + SEARCH_SHELF_TTL,
        );
        assert_eq!(cache.search_shelves.lock().unwrap().len(), 1);
        assert!(
            cache
                .search_shelf_at("new", None, "en", "", start + SEARCH_SHELF_TTL)
                .is_some(),
            "caches top-result under None kind"
        );
    }

    #[test]
    fn trim_idle_clears_cold_caches_and_keeps_recent_lyrics() {
        let cache = ApiCache::new();
        let g = cache.generation();
        let now = Instant::now();
        cache.store_search_shelf_at(
            "q",
            Some(SearchKind::Songs),
            "en",
            "",
            dummy_page("p1"),
            g,
            now,
        );
        cache.store_suggestions("en", "US", "q", vec!["q1".into()], g);
        cache.store_credits(
            "en",
            "US",
            "v1",
            vec![Credit {
                role: "By".into(),
                names: vec!["A".into()],
            }],
            g,
        );
        cache.store_charts_at("en", "US", Charts::default(), g, now);
        cache.store_captions_at("v1", None, g, now);
        cache.store_lyrics_browse_id("v1", Some("MPLYt_1".into()), g);
        for i in 0..80 {
            cache.store_lyrics_browse_id(&format!("ly_{i}"), Some(format!("MPLYt_k{i}")), g);
        }
        for i in 0..24 {
            cache.store_id(
                &cache.related_browse_ids,
                &format!("rel_{i}"),
                Some(format!("MPTRt_{i}")),
                g,
            );
        }
        for i in 0..4 {
            cache.store_timed_lyrics(
                &format!("MPLYt_{i}"),
                Some(Lyrics::plain("hi", "src".into())),
                g,
            );
        }

        cache.trim_idle();

        assert!(
            cache
                .search_shelf_at("q", Some(SearchKind::Songs), "en", "", now)
                .is_none()
        );
        assert_eq!(cache.suggestions("en", "US", "q"), None);
        assert_eq!(cache.credits("en", "US", "v1"), None);
        assert!(cache.charts_at("en", "US", now).is_none());
        assert!(cache.captions_at("v1", now).is_none());
        assert_eq!(cache.lyrics_browse_id("v1"), None, "oldest evicted past 64");
        assert_eq!(cache.lyrics_browse_id("ly_15"), None);
        assert_eq!(
            cache.lyrics_browse_id("ly_16"),
            Some(Some("MPLYt_k16".into()))
        );
        assert_eq!(
            cache.lyrics_browse_id("ly_79"),
            Some(Some("MPLYt_k79".into()))
        );
        assert_eq!(cache.related_browse_id("rel_7"), None);
        assert_eq!(
            cache.related_browse_id("rel_8"),
            Some(Some("MPTRt_8".into()))
        );
        assert_eq!(
            cache.related_browse_id("rel_23"),
            Some(Some("MPTRt_23".into()))
        );
        assert_eq!(cache.timed_lyrics("MPLYt_0"), None);
        assert_eq!(cache.timed_lyrics("MPLYt_1"), None);
        assert!(cache.timed_lyrics("MPLYt_2").is_some());
        assert!(cache.timed_lyrics("MPLYt_3").is_some());
    }

    #[tokio::test]
    async fn coalesces_concurrent_rating_and_hands_lyrics_id_to_waiter() {
        let cache = Arc::new(ApiCache::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(tokio::sync::Notify::new());

        let c1 = Arc::clone(&cache);
        let n1 = Arc::clone(&calls);
        let b1 = Arc::clone(&barrier);
        let first = tokio::spawn(async move {
            c1.coalesce_rating("vid12345678", || {
                let n = Arc::clone(&n1);
                let b = Arc::clone(&b1);
                async move {
                    n.fetch_add(1, Ordering::SeqCst);
                    b.notified().await;
                    Ok((
                        Rating::Like,
                        Some((Some("MPLYt_warm".into()), Some("MPTRt_warm".into()))),
                    ))
                }
            })
            .await
        });

        // Give the leader a moment to register in-flight.
        tokio::task::yield_now().await;
        let c2 = Arc::clone(&cache);
        let n2 = Arc::clone(&calls);
        let second = tokio::spawn(async move {
            c2.coalesce_rating("vid12345678", || {
                let n = Arc::clone(&n2);
                async move {
                    n.fetch_add(1, Ordering::SeqCst);
                    Ok((Rating::Dislike, None))
                }
            })
            .await
        });

        let c3 = Arc::clone(&cache);
        let joined = tokio::spawn(async move { c3.join_rating_tab_ids("vid12345678").await });

        tokio::task::yield_now().await;
        barrier.notify_waiters();

        assert_eq!(first.await.unwrap().unwrap(), Rating::Like);
        assert_eq!(second.await.unwrap().unwrap(), Rating::Like);
        assert_eq!(
            joined.await.unwrap(),
            Some((Some("MPLYt_warm".into()), Some("MPTRt_warm".into())))
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "shared one /next call");
        assert_eq!(
            cache.lyrics_browse_id("vid12345678"),
            Some(Some("MPLYt_warm".into()))
        );
        assert_eq!(
            cache.related_browse_id("vid12345678"),
            Some(Some("MPTRt_warm".into()))
        );
    }

    #[tokio::test]
    async fn coalesces_android_lyrics_and_retries_if_leader_cancels() {
        let cache = Arc::new(ApiCache::new());
        let calls = Arc::new(AtomicUsize::new(0));

        let c1 = Arc::clone(&cache);
        let n1 = Arc::clone(&calls);
        let leader = tokio::spawn(async move {
            c1.coalesce_android_lyrics("MPLYt_1", || {
                let n = Arc::clone(&n1);
                async move {
                    n.fetch_add(1, Ordering::SeqCst);
                    std::future::pending::<Result<AndroidLyricsOutcome>>().await
                }
            })
            .await
        });

        tokio::task::yield_now().await;
        let c2 = Arc::clone(&cache);
        let n2 = Arc::clone(&calls);
        let follower = tokio::spawn(async move {
            c2.coalesce_android_lyrics("MPLYt_1", || {
                let n = Arc::clone(&n2);
                async move {
                    n.fetch_add(1, Ordering::SeqCst);
                    Ok(AndroidLyricsOutcome::Resolved(Some(Box::new(
                        Lyrics::plain("Recovered", "Source: YouTube".into()),
                    ))))
                }
            })
            .await
        });

        tokio::task::yield_now().await;
        leader.abort();

        let outcome = follower.await.unwrap().unwrap();
        assert_eq!(
            outcome,
            AndroidLyricsOutcome::Resolved(Some(Box::new(Lyrics::plain(
                "Recovered",
                "Source: YouTube".into(),
            ))))
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2, "follower retried cleanly");
        assert!(cache.timed_lyrics("MPLYt_1").is_some());
    }
}
