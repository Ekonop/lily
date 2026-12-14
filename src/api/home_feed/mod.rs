//! The personal home feed (`FEmusic_home`).
//! Shelves are held back until every one ranked above them has arrived.

mod parse;

use std::{
    collections::{HashSet, VecDeque},
    future::Future,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use tokio::task::JoinHandle;

use super::{
    Card, CardKind, CardLayout, HomeChip, QueueMode, Section, Track,
    innertube::{ContentLocale, Error, Query, masks},
    parse::proto::{field, unbase64},
};
use crate::i18n::{self, tr_noop};
use parse::{first_page, next_page};

/// Continuations fetched at most after the first page; the whole feed is
/// five or six pages.
const CONTINUATIONS: usize = 8;
/// Pages after the first asked for together, keeping speculative waste down.
/// `Feed::next` sends exactly two.
const AT_ONCE: usize = 2;
/// The shelves Home shows, in order: those made from the account's own
/// listening, each by every English title YouTube has given it.
const SHELVES: [&[&str]; 6] = [
    &[LISTEN_AGAIN],
    &[SONG_MIXES, tr_noop!("Quick picks")],
    &[tr_noop!("Forgotten favorites")],
    &[tr_noop!("Trending songs for you")],
    &[MIXED_FOR_YOU],
    &[tr_noop!("Fresh finds, old favorites")],
];
pub const LISTEN_AGAIN: &str = tr_noop!("Listen again");
const SONG_MIXES: &str = tr_noop!("Song mixes");
const MIXED_FOR_YOU: &str = tr_noop!("Mixed for you");
/// Song mixes' place in `SHELVES`.
const SONG_LIST: usize = 1;
/// Shelves known by the page their title links to, whatever their title.
const LINKED: [(&str, &str); 2] = [
    ("FEmusic_listen_again", LISTEN_AGAIN),
    ("FEmusic_mixed_for_you", MIXED_FOR_YOU),
];

/// The title Home knows a shelf linking to `id` by.
fn linked(id: &str) -> Option<&'static str> {
    LINKED
        .iter()
        .find(|(page, _)| *page == id)
        .map(|(_, title)| *title)
}

/// Extra English shelf titles shown on Home or genre pages that we translate.
const EXTRA_SHELVES: [&str; 3] = [
    tr_noop!("Covers and remixes"),
    tr_noop!("Featured playlists for you"),
    tr_noop!("Live performances"),
];

/// The place in `SHELVES` of a shelf so titled.
fn slot(title: &str) -> Option<usize> {
    SHELVES.iter().position(|names| names.contains(&title))
}

/// A shelf's title as Home shows it: one it knows in the app's language,
/// as the feed and its copies keep YouTube's English.
pub fn shelf_title(title: &str) -> &str {
    SHELVES
        .iter()
        .copied()
        .flatten()
        .chain(EXTRA_SHELVES.iter())
        .copied()
        .find(|&name| name == title)
        .map_or(title, i18n::text)
}

/// A song list of a title Home doesn't know.
fn unknown_songs(section: &Section) -> bool {
    matches!(section, Section::Tracks { .. }) && slot(section.title()).is_none()
}

/// Songs played lately that join Listen again, which YouTube fills with
/// older favourites and seldom the latest plays, one after every
/// `RECENT_EVERY` of YouTube's own, so they never lead it.
const RECENT: usize = 5;
const RECENT_EVERY: usize = 3;

const ATTEMPTS: u32 = 4;
const MADE_PAGE_ATTEMPTS: u32 = 2;
const PREFETCH_LIMIT: usize = 2;
const PREFETCH_TTL: Duration = Duration::from_secs(60);

/// One page's parsed shelves and next continuation token.
type RawPage = (Vec<Section>, Option<String>);
/// Shelves read across one or more batch pages, the trailing token, and how many pages were consumed.
type BatchPages = (Vec<Section>, Option<String>, usize);

#[derive(Debug, Clone)]
struct PageError {
    message: String,
    refused: bool,
}

impl PageError {
    fn from_innertube(e: Error) -> Self {
        Self {
            refused: refused(&e),
            message: e.to_string(),
        }
    }

    fn parse(message: String) -> Self {
        Self {
            message,
            refused: false,
        }
    }
}

/// YouTube refuses a share of signed-in feed requests, in bursts, with "400:
/// Request contains an invalid argument", and answers the same one moments later.
fn refused(e: &Error) -> bool {
    matches!(e, Error::Status(400, _))
}

/// Which page of the feed to ask for.
#[derive(Clone, Copy)]
enum FeedPage<'a> {
    /// The first, through the mood chip with these `params` if any.
    First(Option<&'a str>),
    /// The one this continuation token names.
    After(&'a str),
}

/// A page of the feed, asked again while refused.
async fn browse_feed(q: &Query, page: FeedPage<'_>, attempts: u32) -> Result<String, PageError> {
    // Only plain Home lists the chips; a mood feed's copy would go unread.
    let mask = match page {
        FeedPage::First(None) => masks::HOME_FEED,
        _ => masks::browse(true),
    };
    let q = q.clone().field_mask(mask);
    let mut attempt = 1;
    loop {
        let answer = match page {
            FeedPage::First(params) => q.browse("FEmusic_home", params).await,
            FeedPage::After(token) => q.continuation("browse", token).await,
        };
        match answer {
            Ok(json) => return Ok(json),
            Err(e) if attempt < attempts && refused(&e) => {
                log::debug!("the home feed was refused, asking again: {e}");
                tokio::time::sleep(Duration::from_millis(300 * u64::from(attempt))).await;
                attempt += 1;
            }
            Err(e) => return Err(PageError::from_innertube(e)),
        }
    }
}

async fn fetch_continuation_page(
    q: Query,
    token: String,
    language: String,
    attempts: u32,
) -> Result<RawPage, PageError> {
    let body = browse_feed(&q, FeedPage::After(&token), attempts).await?;
    next_page(&body, &language).map_err(PageError::parse)
}

/// One in-flight batch of Home continuation pages, aborting any unused tasks on drop.
pub struct HomeBatch {
    tokens: Vec<String>,
    locale: ContentLocale,
    created: Instant,
    /// True for a tail split off after early release, whose first page ran with fewer attempts.
    sliced: bool,
    tasks: Vec<Option<JoinHandle<Result<RawPage, PageError>>>>,
}

impl Drop for HomeBatch {
    fn drop(&mut self) {
        self.cancel_from(0);
    }
}

impl HomeBatch {
    fn start<F, Fut>(tokens: Vec<String>, locale: ContentLocale, mut fetch: F) -> Self
    where
        F: FnMut(String, u32) -> Fut,
        Fut: Future<Output = Result<RawPage, PageError>> + Send + 'static,
    {
        let tasks = tokens
            .iter()
            .enumerate()
            .map(|(i, token)| {
                let attempts = if i == 0 { ATTEMPTS } else { MADE_PAGE_ATTEMPTS };
                Some(tokio::spawn(fetch(token.clone(), attempts)))
            })
            .collect();
        Self {
            tokens,
            locale,
            created: Instant::now(),
            sliced: false,
            tasks,
        }
    }

    fn cancel_from(&mut self, from: usize) {
        for slot in self.tasks.iter_mut().skip(from) {
            if let Some(handle) = slot.take() {
                handle.abort();
            }
        }
    }

    /// Reads pages in order until `stop_when` fires, a page fails, or tokens diverge,
    /// handing back any still-in-flight tail so the next step can consume it.
    async fn read<F, Fut, P>(
        &mut self,
        mut retry: Option<F>,
        mut stop_when: P,
    ) -> Result<(BatchPages, Option<Self>), PageError>
    where
        F: FnMut(String, u32) -> Fut,
        Fut: Future<Output = Result<RawPage, PageError>>,
        P: FnMut(&[Section], Option<&str>, usize) -> bool,
    {
        let mut sections = Vec::new();
        let mut next = None;
        for index in 0..self.tokens.len() {
            let Some(handle) = self.tasks[index].take() else {
                break;
            };
            let mut answer = match handle.await {
                Ok(res) => res,
                Err(e) => Err(PageError::parse(e.to_string())),
            };
            // A sliced tail's first page ran with fewer attempts; give a refusal the remaining ones.
            if index == 0
                && self.sliced
                && let Err(ref e) = answer
                && e.refused
                && let Some(ref mut f) = retry
            {
                let extra = ATTEMPTS.saturating_sub(MADE_PAGE_ATTEMPTS).max(1);
                answer = f(self.tokens[0].clone(), extra).await;
            }
            let (more, page_next) = match answer {
                Ok(page) => page,
                Err(e) => {
                    self.cancel_from(index + 1);
                    if index == 0 {
                        return Err(e);
                    }
                    log::debug!("a later page of the home feed failed: {}", e.message);
                    return Ok(((sections, next, index), None));
                }
            };
            sections.extend(more);
            next = page_next;
            let read = index + 1;
            let leads_on = read >= self.tokens.len() || next.as_deref() == Some(&self.tokens[read]);
            if !leads_on {
                if next.is_some() {
                    log::debug!("the home feed's tokens no longer match the pages made");
                }
                self.cancel_from(read);
                return Ok(((sections, next, read), None));
            }
            if stop_when(&sections, next.as_deref(), read) {
                let tail = if read < self.tokens.len() {
                    let tokens = self.tokens.split_off(read);
                    let tasks = self.tasks.split_off(read);
                    Some(Self {
                        tokens,
                        locale: self.locale.clone(),
                        created: self.created,
                        sliced: true,
                        tasks,
                    })
                } else {
                    None
                };
                return Ok(((sections, next, read), tail));
            }
        }
        Ok(((sections, next, self.tokens.len()), None))
    }
}

/// Bounded in-flight cache for eagerly started Home continuation batches.
pub struct HomePrefetch {
    max_age: Duration,
    entries: Arc<Mutex<VecDeque<HomeBatch>>>,
}

impl Default for HomePrefetch {
    fn default() -> Self {
        Self::new()
    }
}

impl HomePrefetch {
    pub fn new() -> Self {
        Self::with_max_age(PREFETCH_TTL)
    }

    fn with_max_age(max_age: Duration) -> Self {
        Self {
            max_age,
            entries: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    pub fn store(&self, batch: HomeBatch) {
        let Some(token) = batch.tokens.first().cloned() else {
            return;
        };
        let now = Instant::now();
        let age = now.saturating_duration_since(batch.created);
        if age >= self.max_age {
            return;
        }
        {
            let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            entries.retain(|b| now.saturating_duration_since(b.created) < self.max_age);
            entries.retain(|b| b.tokens.first() != Some(&token));
            while entries.len() >= PREFETCH_LIMIT {
                entries.pop_front();
            }
            entries.push_back(batch);
        }
        // Drop and abort an untouched batch once its TTL passes so it never lingers.
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let weak = Arc::downgrade(&self.entries);
            let max_age = self.max_age;
            let wait = self.max_age - age;
            rt.spawn(async move {
                tokio::time::sleep(wait).await;
                if let Some(entries) = weak.upgrade() {
                    let now = Instant::now();
                    entries
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .retain(|b| now.saturating_duration_since(b.created) < max_age);
                }
            });
        }
    }

    pub fn take(&self, token: &str, locale: &ContentLocale) -> Option<HomeBatch> {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        entries.retain(|b| now.saturating_duration_since(b.created) < self.max_age);
        let pos = entries.iter().position(|b| {
            b.tokens.first().map(String::as_str) == Some(token) && b.locale == *locale
        })?;
        entries.remove(pos)
    }

    pub fn clear(&self) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

/// The first page's continuation token and the next page's. Tokens differ only in
/// their start shelf: field 1 in 80226972.3 and +1 in 15.318126543.1, each base64.
fn later_tokens(token: &str) -> Option<[String; AT_ONCE]> {
    use base64::Engine as _;
    let (outer, outer_b64) = unbase64(token.replace("%3D", "=").as_bytes())?;
    let browse = field(&outer, 80_226_972)?;
    let text = field(&outer[browse.clone()], 3)?;
    let text = browse.start + text.start..browse.start + text.end;
    let (inner, inner_b64) = unbase64(&outer[text.clone()])?;
    let first = field(&inner, 1)?;
    let nested_text = field(&inner, 15)?;
    let (nested, nested_b64) = unbase64(&inner[nested_text.clone()])?;
    let next = field(&nested, 318_126_543)?;
    let value = field(&nested[next.clone()], 1)?;
    let value = next.start + value.start..next.start + value.end;
    // The second page starts where the first ended: the page length.
    let (&[step], &[after]) = (&inner[first.clone()], &nested[value.clone()]) else {
        return None;
    };
    // Bound first, so `step + 1` can't overflow.
    if step == 0 || usize::from(step) * AT_ONCE + 1 >= 0x80 || after != step + 1 {
        return None;
    }
    let tokens: [String; AT_ONCE] = std::array::from_fn(|page| {
        let shelf = step * (page as u8 + 1);
        let (mut outer, mut inner, mut nested) = (outer.clone(), inner.clone(), nested.clone());
        nested[value.start] = shelf + 1;
        inner[first.start] = shelf;
        inner[nested_text.clone()].copy_from_slice(nested_b64.encode(&nested).as_bytes());
        outer[text.clone()].copy_from_slice(inner_b64.encode(&inner).as_bytes());
        outer_b64.encode(&outer).replace('=', "%3D")
    });
    (tokens[0] == token).then_some(tokens)
}

/// YouTube orders the shelves differently on every load, so each is held back
/// until every one above it in `SHELVES` has arrived, and nothing shown moves.
#[derive(Debug, Clone)]
pub struct Feed {
    held: Vec<Section>,
    /// The next page's, until the last page or `CONTINUATIONS` are read.
    token: Option<String>,
    pages_left: usize,
    /// The place in `SHELVES` of the next shelf to show.
    next: usize,
    /// Locale page 1 asked for, kept for continuations and prefetch.
    locale: ContentLocale,
    /// A mood chip's feed, whose shelves are its own, so each shows as it comes.
    mood: bool,
}

impl Feed {
    /// The first page, through the mood chip with `params` if any, and plain Home's chips;
    /// starts the 2-page continuation batch in `prefetch` when more follows.
    pub async fn first(
        q: &Query,
        params: Option<&str>,
        prefetch: Option<&HomePrefetch>,
    ) -> Result<(Self, Vec<Section>, Vec<HomeChip>), String> {
        let q = q.pinned();
        let locale = q.resolved_locale();
        let body = browse_feed(&q, FeedPage::First(params), ATTEMPTS)
            .await
            .map_err(|e| e.message)?;
        let (held, token, chips) = first_page(&body, locale.hl())?;
        let mut feed = Self {
            held,
            token,
            pages_left: CONTINUATIONS,
            next: 0,
            locale,
            mood: params.is_some(),
        };
        let sections = feed.release();
        feed.prefetch_first(&q, prefetch);
        Ok((feed, sections, chips))
    }

    /// Only the plain feed uses the prefetch, so a mood's batches never evict its.
    fn prefetch<'a>(&self, prefetch: Option<&'a HomePrefetch>) -> Option<&'a HomePrefetch> {
        prefetch.filter(|_| !self.mood)
    }

    fn prefetch_first(&self, q: &Query, prefetch: Option<&HomePrefetch>) {
        let (Some(cache), Some(tok)) = (self.prefetch(prefetch), self.token.as_deref()) else {
            return;
        };
        let Some(tokens) = later_tokens(tok) else {
            return;
        };
        let q = q.clone().locale(self.locale.clone());
        let lang = self.locale.hl().to_owned();
        let batch = HomeBatch::start(tokens.to_vec(), self.locale.clone(), move |t, attempts| {
            fetch_continuation_page(q.clone(), t, lang.clone(), attempts)
        });
        cache.store(batch);
    }

    pub fn done(&self) -> bool {
        self.token.is_none()
    }

    /// Reads the next page or eagerly started batch, releasing early when `stop_on_top` is set
    /// and storing any unused tail only if the feed still has shelves left to find.
    pub async fn next_step(
        &mut self,
        q: &Query,
        prefetch: Option<&HomePrefetch>,
        stop_on_top: bool,
    ) -> Result<Vec<Section>, String> {
        let Some(token) = self.token.take() else {
            return Ok(self.release());
        };
        let prefetch = self.prefetch(prefetch);
        let q = q.clone().locale(self.locale.clone());
        let mut batch = prefetch.and_then(|p| p.take(&token, &self.locale));
        if batch.is_none()
            && self.pages_left == CONTINUATIONS
            && let Some(tokens) = later_tokens(&token)
        {
            let q = q.clone();
            let lang = self.locale.hl().to_owned();
            batch = Some(HomeBatch::start(
                tokens.to_vec(),
                self.locale.clone(),
                move |t, attempts| fetch_continuation_page(q.clone(), t, lang.clone(), attempts),
            ));
        }
        if let Some(mut batch) = batch {
            let q_retry = q.clone();
            let lang = self.locale.hl().to_owned();
            let wanted_slot = self.next;
            let ((more, next_tok, pages), tail) = batch
                .read(
                    Some(move |t: String, attempts: u32| {
                        fetch_continuation_page(q_retry.clone(), t, lang.clone(), attempts)
                    }),
                    |sections, next, _| {
                        stop_on_top
                            && (next.is_none()
                                || sections
                                    .iter()
                                    .any(|s| slot(s.title()) == Some(wanted_slot)))
                    },
                )
                .await
                .map_err(|e| e.message)?;
            self.held.extend(more);
            self.pages_left = self.pages_left.saturating_sub(pages);
            self.token = next_tok.filter(|_| self.pages_left > 0);
            return Ok(self.finish_step(tail, prefetch));
        }
        let page = fetch_continuation_page(q, token, self.locale.hl().to_owned(), ATTEMPTS)
            .await
            .map_err(|e| e.message)?;
        self.add(page);
        Ok(self.release())
    }

    /// Releases ready shelves first, dropping any trailing batch if all shelves are now in.
    fn finish_step(
        &mut self,
        tail: Option<HomeBatch>,
        prefetch: Option<&HomePrefetch>,
    ) -> Vec<Section> {
        let released = self.release();
        if !self.done()
            && let (Some(cache), Some(tail)) = (prefetch, tail)
        {
            cache.store(tail);
        }
        released
    }

    fn add(&mut self, (more, token): RawPage) {
        self.held.extend(more);
        self.pages_left = self.pages_left.saturating_sub(1);
        self.token = token.filter(|_| self.pages_left > 0);
    }

    /// The shelves whose betters in `SHELVES` are all in. Should none come, as
    /// when YouTube renames them, the feed is kept whole rather than left empty.
    pub fn release(&mut self) -> Vec<Section> {
        let done = self.done();
        let wanted = |s: &Section| slot(s.title()).is_some();
        let mut out = if self.mood || done && self.next == 0 && !self.held.iter().any(wanted) {
            std::mem::take(&mut self.held)
        } else {
            let mut out = Vec::new();
            while let Some(names) = SHELVES.get(self.next) {
                let mut found = self.held.iter().position(|s| names.contains(&s.title()));
                if found.is_none() && done && self.next == SONG_LIST {
                    // shortcut: any unknown song list stands in for a missing
                    // Song mixes; add its new name to `SHELVES` once this warns.
                    found = self.held.iter().position(unknown_songs);
                    if let Some(i) = found {
                        log::warn!(
                            "home feed: took {:?} for {:?}",
                            self.held[i].title(),
                            names[0]
                        );
                    }
                }
                match found {
                    Some(i) => out.push(self.held.remove(i)),
                    None if !done => break,
                    None => log::debug!("the home feed has no {:?} shelf", names[0]),
                }
                self.next += 1;
            }
            out
        };
        // Once one has shown the feed won't be kept whole, so hold only the
        // shelves still to come, and read no further page once all have.
        if self.next > 0 {
            let next = self.next;
            self.held.retain(|s| match slot(s.title()) {
                Some(at) => at >= next,
                None => next <= SONG_LIST && unknown_songs(s),
            });
            if next == SHELVES.len() {
                self.token = None;
            }
        }
        // List shelves such as Song mixes play with a radio after them, as
        // YouTube Music does, rather than the shelf's songs on their own.
        for section in &mut out {
            if let Section::Tracks { mode, .. } = section {
                *mode = QueueMode::Radio;
            }
        }
        out
    }
}

/// A whole feed, such as the saved one, as `Feed::release` shows it.
pub fn arrange(sections: Vec<Section>) -> Vec<Section> {
    let mut feed = Feed {
        held: sections,
        token: None,
        pages_left: 0,
        next: 0,
        locale: ContentLocale::ENGLISH,
        mood: false,
    };
    feed.release()
}

/// Mixes recent plays into Listen again, skipping hidden cards and refilling any gaps.
pub fn add_recent<'a>(
    sections: &mut Vec<Section>,
    recent: impl Iterator<Item = &'a Track>,
    hidden: &HashSet<(&'static str, String)>,
) {
    let hidden_borrowed: Option<HashSet<(&str, &str)>> =
        (hidden.len() > 8).then(|| hidden.iter().map(|(k, id)| (*k, id.as_str())).collect());
    let hides = |kind: CardKind, id: &str| {
        if hidden.is_empty() {
            return false;
        }
        let key = (kind.as_str(), id);
        match &hidden_borrowed {
            Some(set) => set.contains(&key),
            None => hidden.iter().any(|(k, hid)| *k == key.0 && hid == key.1),
        }
    };
    let recent = recent.filter(|t| !hides(CardKind::Song, &t.id));
    if let Some(index) = sections.iter().position(|s| s.title() == LISTEN_AGAIN) {
        let Section::Cards { cards, .. } = &mut sections[index] else {
            return;
        };
        let before = cards.len();
        cards.retain(|c| !hides(c.kind, &c.id));
        if !cards.is_empty() {
            let count = cards.len();
            let (fresh, fill) = {
                let picked: HashSet<&str> = cards.iter().map(|c| c.id.as_str()).collect();
                let mut unpicked = recent.filter(|t| !picked.contains(t.id.as_str()));
                // slots first so zip stops without pulling an extra recent play
                let fresh: Vec<(usize, Card)> = (RECENT_EVERY..count)
                    .step_by(RECENT_EVERY + 1)
                    .take(RECENT)
                    .zip(&mut unpicked)
                    .map(|(slot, track)| (slot, Card::song(track)))
                    .collect();
                // fill the gaps hidden cards left so the shelf keeps its length
                let fill: Vec<Card> = unpicked.take(before - count).map(Card::song).collect();
                (fresh, fill)
            };
            for (slot, card) in fresh {
                cards.insert(slot, card);
            }
            cards.truncate(count);
            cards.extend(fill);
            return;
        }
        // drop the empty shelf when everything is hidden so recent plays can rebuild it
        sections.remove(index);
    }
    let cards: Vec<Card> = recent.take(RECENT).map(Card::song).collect();
    if !cards.is_empty() {
        sections.insert(
            0,
            Section::Cards {
                title: LISTEN_AGAIN.to_owned(),
                cards,
                layout: CardLayout::Carousel,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A first page's token in YouTube's layout.
    fn feed_token(shelf: u8) -> String {
        use crate::proto::push_bytes_field;
        use base64::{Engine as _, engine::general_purpose as gp};
        // Fields to step over: varint, fixed32, fixed64.
        let mut nested = vec![
            0x18, 0xac, 0x02, 0x25, 1, 2, 3, 4, 0x29, 1, 2, 3, 4, 5, 6, 7, 8,
        ];
        push_bytes_field(&mut nested, 11, b"snapshot_a-c");
        push_bytes_field(&mut nested, 318_126_543, &[0x08, shelf + 1]);
        let mut inner = vec![0x08, shelf];
        push_bytes_field(
            &mut inner,
            15,
            gp::URL_SAFE_NO_PAD.encode(nested).as_bytes(),
        );
        let mut browse = Vec::new();
        push_bytes_field(&mut browse, 2, b"FEmusic_home");
        push_bytes_field(&mut browse, 3, gp::STANDARD.encode(inner).as_bytes());
        let mut outer = Vec::new();
        push_bytes_field(&mut outer, 80_226_972, &browse);
        gp::STANDARD.encode(&outer).replace('=', "%3D")
    }

    #[test]
    fn makes_the_later_pages_tokens() {
        let token = feed_token(3);
        assert!(token.ends_with("%3D"), "padded, as YouTube's are");
        let tokens = later_tokens(&token).expect("laid out as YouTube's");
        assert_eq!(tokens, [3, 6].map(feed_token));
        assert_eq!(later_tokens("not a token"), None);
        // Short of the padding, which is optional.
        for len in 0..token.len() - "%3D".len() {
            assert_eq!(later_tokens(&token[..len]), None, "cut at {len}");
        }
        assert_eq!(later_tokens(&feed_token(0)), None, "no page length");
        assert_eq!(later_tokens(&feed_token(64)), None, "past one byte");
    }

    #[test]
    fn retries_only_refusals() {
        assert!(refused(&Error::Status(400, "invalid argument".into())));
        assert!(!refused(&Error::Status(401, String::new())));
        assert!(!refused(&Error::Status(404, String::new())));
        assert!(!refused(&Error::Failed("network".into())));
    }

    fn track(id: &str) -> Track {
        Track {
            id: id.to_owned(),
            title: id.to_owned(),
            ..Track::default()
        }
    }

    fn shelf(title: &str, ids: &[&str]) -> Section {
        Section::Cards {
            title: title.to_owned(),
            cards: ids
                .iter()
                .map(|id| Card {
                    kind: CardKind::Song,
                    id: (*id).to_owned(),
                    title: (*id).to_owned(),
                    subtitle: String::new(),
                    thumb: None,
                    track: Some(Box::new(track(id))),
                })
                .collect(),
            layout: CardLayout::Carousel,
        }
    }

    fn ids(section: &Section) -> Vec<&str> {
        match section {
            Section::Cards { cards, .. } => cards.iter().map(|c| c.id.as_str()).collect(),
            Section::Tracks { tracks, .. } => tracks.iter().map(|t| t.id.as_str()).collect(),
        }
    }

    fn titles(sections: &[Section]) -> Vec<&str> {
        sections.iter().map(Section::title).collect()
    }

    fn feed(held: Vec<Section>) -> Feed {
        Feed {
            held,
            token: Some("next".to_owned()),
            pages_left: 3,
            next: 0,
            locale: ContentLocale::ENGLISH,
            mood: false,
        }
    }

    #[test]
    fn a_mood_feed_shows_each_shelf_as_it_comes() {
        let mut mood = Feed {
            mood: true,
            ..feed(vec![shelf("Relaxing pop", &["a"]), shelf("Calm", &["b"])])
        };
        assert_eq!(titles(&mood.release()), ["Relaxing pop", "Calm"]);
        assert!(!mood.done(), "its next page still comes");
        mood.add((vec![shelf("Listen again", &["c"])], None));
        assert_eq!(titles(&mood.release()), ["Listen again"]);
        assert!(mood.done());
    }

    #[tokio::test]
    async fn home_batch_releases_early_and_preserves_tail_with_refusal_retry() {
        use std::sync::{
            Arc,
            atomic::{AtomicU32, Ordering},
        };

        let retried = Arc::new(AtomicU32::new(0));
        let tokens: Vec<String> = ["t1", "t2", "t3"].into_iter().map(str::to_owned).collect();
        let mut batch =
            HomeBatch::start(tokens, ContentLocale::ENGLISH, |tok, attempts| async move {
                match tok.as_str() {
                    "t1" => {
                        assert_eq!(attempts, ATTEMPTS);
                        Ok((vec![shelf("Listen again", &["a"])], Some("t2".into())))
                    }
                    "t2" => {
                        assert_eq!(attempts, MADE_PAGE_ATTEMPTS);
                        Err(PageError {
                            message: "400".into(),
                            refused: true,
                        })
                    }
                    "t3" => Ok((vec![shelf("Mixed for you", &["m"])], None)),
                    _ => unreachable!(),
                }
            });
        let ((pages, next, count), tail) = batch
            .read::<fn(String, u32) -> std::future::Ready<Result<RawPage, PageError>>, _, _>(
                None,
                |sections, _, _| sections.iter().any(|s| slot(s.title()) == Some(0)),
            )
            .await
            .unwrap();
        assert_eq!(titles(&pages), ["Listen again"]);
        assert_eq!(next.as_deref(), Some("t2"));
        assert_eq!(count, 1);

        let mut tail = tail.expect("unused pages kept in flight");
        assert!(tail.sliced);
        let retried_clone = Arc::clone(&retried);
        let ((more, end, tail_count), rest) = tail
            .read(
                Some(move |tok: String, extra: u32| {
                    retried_clone.fetch_add(1, Ordering::Relaxed);
                    async move {
                        assert_eq!(tok, "t2");
                        assert_eq!(extra, ATTEMPTS - MADE_PAGE_ATTEMPTS);
                        Ok((vec![shelf("Quick picks", &["q"])], Some("t3".into())))
                    }
                }),
                |_, _, _| false,
            )
            .await
            .unwrap();
        assert_eq!(retried.load(Ordering::Relaxed), 1);
        assert_eq!(titles(&more), ["Quick picks", "Mixed for you"]);
        assert_eq!(end, None);
        assert_eq!(tail_count, 2);
        assert!(rest.is_none());
    }

    #[tokio::test]
    async fn home_batch_cancels_trailing_pages_on_divergence_or_end() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let cancelled = Arc::new(AtomicBool::new(false));
        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let tokens = vec!["t1".into(), "t2".into()];
        let flag = Arc::clone(&cancelled);
        let mut batch = HomeBatch::start(tokens, ContentLocale::ENGLISH, move |tok, _| {
            let flag = Arc::clone(&flag);
            async move {
                if tok == "t1" {
                    Ok((vec![shelf("Listen again", &["a"])], Some("diverged".into())))
                } else {
                    let _guard = DropFlag(flag);
                    std::future::pending::<()>().await;
                    unreachable!()
                }
            }
        });
        let ((pages, next, read), tail) = batch
            .read::<fn(String, u32) -> std::future::Ready<Result<RawPage, PageError>>, _, _>(
                None,
                |_, _, _| false,
            )
            .await
            .unwrap();
        assert_eq!(titles(&pages), ["Listen again"]);
        assert_eq!(next.as_deref(), Some("diverged"));
        assert_eq!(read, 1);
        assert!(tail.is_none());
        tokio::task::yield_now().await;
        assert!(cancelled.load(Ordering::SeqCst), "trailing task aborted");
    }

    #[tokio::test]
    async fn home_prefetch_caps_entries_and_expires_old_batches() {
        let locale = ContentLocale::ENGLISH;
        let ja = ContentLocale::new(Some("ja".into()), None);
        let mk = |tok: &str| {
            HomeBatch::start(vec![tok.into()], locale.clone(), |_, _| async {
                Ok((Vec::new(), None))
            })
        };
        let cache = HomePrefetch::new();
        cache.store(mk("a"));
        cache.store(mk("b"));
        cache.store(mk("c"));
        assert!(
            cache.take("a", &locale).is_none(),
            "oldest evicted at cap 2"
        );
        assert!(cache.take("b", &ja).is_none(), "locale must match");
        assert!(cache.take("b", &locale).is_some());
        cache.clear();
        assert!(cache.take("c", &locale).is_none());

        let short = HomePrefetch::with_max_age(Duration::from_millis(5));
        short.store(mk("x"));
        tokio::time::sleep(Duration::from_millis(15)).await;
        assert!(short.take("x", &locale).is_none(), "expired after TTL");

        // Already-expired batches are dropped on store instead of entering the cache.
        let mut expired = mk("stale");
        expired.created = Instant::now()
            .checked_sub(Duration::from_secs(120))
            .unwrap_or_else(Instant::now);
        let zero = HomePrefetch::with_max_age(Duration::ZERO);
        zero.store(expired);
        assert!(zero.take("stale", &locale).is_none());
    }

    #[tokio::test]
    async fn finish_step_drops_prefetch_tail_when_feed_is_done() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let cancelled = Arc::new(AtomicBool::new(false));
        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let pending_batch = |tok: &str, flag: Arc<AtomicBool>| {
            HomeBatch::start(vec![tok.into()], ContentLocale::ENGLISH, move |_, _| {
                let guard = DropFlag(Arc::clone(&flag));
                async move {
                    let _guard = guard;
                    std::future::pending::<()>().await;
                    unreachable!()
                }
            })
        };

        let cache = HomePrefetch::new();
        let all: Vec<Section> = SHELVES
            .iter()
            .map(|names| shelf(names[0], &["x"]))
            .collect();
        let mut full = feed(all);
        let tail = pending_batch("t_done", Arc::clone(&cancelled));
        tokio::task::yield_now().await;
        let shown = full.finish_step(Some(tail), Some(&cache));
        assert_eq!(shown.len(), SHELVES.len());
        assert!(full.done());
        assert!(
            cache.take("t_done", &ContentLocale::ENGLISH).is_none(),
            "done feed never stores trailing batch"
        );
        tokio::task::yield_now().await;
        assert!(
            cancelled.load(Ordering::SeqCst),
            "orphaned trailing task aborted immediately"
        );

        let keep_flag = Arc::new(AtomicBool::new(false));
        let mut partial = feed(vec![shelf("Listen again", &["a"])]);
        let tail = pending_batch("t_keep", Arc::clone(&keep_flag));
        let shown = partial.finish_step(Some(tail), Some(&cache));
        assert_eq!(titles(&shown), ["Listen again"]);
        assert!(!partial.done());
        assert!(
            cache.take("t_keep", &ContentLocale::ENGLISH).is_some(),
            "incomplete feed keeps trailing batch"
        );
    }

    #[test]
    fn releases_shelves_from_the_top_down() {
        let mut feed = feed(vec![
            shelf("Forgotten favorites", &["f"]),
            shelf("Recaps", &["r"]),
            shelf("Listen again", &["a"]),
        ]);
        let mut shown = feed.release();
        assert_eq!(
            titles(&shown),
            ["Listen again"],
            "Forgotten favorites waits for Quick picks"
        );
        assert_eq!(
            titles(&feed.held),
            ["Forgotten favorites"],
            "a shelf Home will not show is let go once one has shown"
        );

        let quick_picks = Section::Tracks {
            title: "Quick picks".to_owned(),
            tracks: vec![track("q")],
            mode: QueueMode::Section,
            numbered: false,
        };
        feed.held.extend([
            shelf("Mixed for you", &["m"]),
            quick_picks,
            shelf("Listen again", &["b"]),
        ]);
        shown.extend(feed.release());
        assert_eq!(
            titles(&shown),
            ["Listen again", "Quick picks", "Forgotten favorites"],
            "Mixed for you waits for Trending songs for you, which may yet come"
        );
        assert!(
            matches!(
                shown[1],
                Section::Tracks {
                    mode: QueueMode::Radio,
                    ..
                }
            ),
            "a Quick pick plays with a radio after it"
        );

        feed.token = None;
        shown.extend(feed.release());
        assert_eq!(
            titles(&shown),
            [
                "Listen again",
                "Quick picks",
                "Forgotten favorites",
                "Mixed for you"
            ],
            "the rest once the feed ends"
        );
        assert_eq!(ids(&shown[0]), ["a"], "the first of two with one title");
    }

    #[test]
    fn keeps_a_renamed_feed_whole_once_it_ends() {
        let mut feed = feed(vec![shelf("Neu", &["n"]), shelf("Alt", &["o"])]);
        assert!(!feed.done());
        assert!(
            feed.release().is_empty(),
            "nothing yet: Listen again may come"
        );
        feed.token = None;
        assert_eq!(titles(&feed.release()), ["Neu", "Alt"]);
    }

    #[test]
    fn stops_reading_once_every_shelf_has_shown() {
        let mut feed = feed(
            SHELVES
                .iter()
                .map(|names| shelf(names[0], &["x"]))
                .collect(),
        );
        assert_eq!(feed.release().len(), SHELVES.len());
        assert!(feed.done(), "no page could add a shelf");
    }

    #[test]
    fn arranges_a_whole_feed() {
        let arranged = arrange(vec![
            shelf("Quick picks", &["q"]),
            shelf("Recaps", &["r"]),
            shelf("Listen again", &["a"]),
        ]);
        assert_eq!(titles(&arranged), ["Listen again", "Quick picks"]);
    }

    fn songs(title: &str, id: &str) -> Section {
        Section::Tracks {
            title: title.to_owned(),
            tracks: vec![track(id)],
            mode: QueueMode::Section,
            numbered: false,
        }
    }

    #[test]
    fn knows_song_mixes_by_either_name() {
        for name in ["Song mixes", "Quick picks"] {
            let arranged = arrange(vec![
                songs("Covers and remixes", "c"),
                songs(name, "q"),
                shelf("Listen again", &["a"]),
            ]);
            assert_eq!(titles(&arranged), ["Listen again", name]);
        }
    }

    #[test]
    fn takes_an_unknown_song_list_for_a_renamed_song_mixes() {
        let mut feed = feed(vec![
            shelf("Listen again", &["a"]),
            shelf("Forgotten favorites", &["f"]),
            shelf("Albums for you", &["al"]),
        ]);
        assert_eq!(titles(&feed.release()), ["Listen again"]);
        feed.held.push(songs("Songs for now", "s"));
        assert!(feed.release().is_empty(), "Song mixes may yet come");
        feed.held.push(songs("Covers and remixes", "c"));
        feed.token = None;
        assert_eq!(
            titles(&feed.release()),
            ["Songs for now", "Forgotten favorites"],
            "the first unknown song list, once the feed ends"
        );
    }

    #[test]
    fn listen_again_mixes_in_recent_plays() {
        let none = HashSet::new();
        let mut sections = vec![
            shelf("Listen again", &["a", "b", "c", "d", "e", "f", "g"]),
            shelf("Mixed for you", &["m"]),
        ];
        let recent = [track("c"), track("x"), track("y"), track("z")];
        add_recent(&mut sections, recent.iter(), &none);
        assert_eq!(
            ids(&sections[0]),
            ["a", "b", "c", "x", "d", "e", "f"],
            "YouTube's lead, one recent play after every three, c left where it was, length kept"
        );
        assert_eq!(ids(&sections[1]), ["m"]);

        let youtube: Vec<String> = (0..19).map(|i| i.to_string()).collect();
        let youtube: Vec<&str> = youtube.iter().map(String::as_str).collect();
        let mut sections = vec![shelf("Listen again", &youtube)];
        let recent: Vec<Track> = ["r1", "r2", "r3", "r4", "r5"].map(track).into();
        add_recent(&mut sections, recent.iter(), &none);
        let shown = ids(&sections[0]);
        assert_eq!(shown.len(), 19);
        let at: Vec<usize> = (0..19).filter(|&i| shown[i].starts_with('r')).collect();
        assert_eq!(at, [3, 7, 11, 15], "as many as fit, never first");

        let mut sections = vec![shelf("Quick picks", &["q"])];
        let recent = [track("c"), track("d")];
        add_recent(&mut sections, recent.iter(), &none);
        assert_eq!(
            sections[0].title(),
            "Listen again",
            "made when the feed has none"
        );
        assert_eq!(ids(&sections[0]), ["c", "d"]);

        let mut sections = vec![shelf("Listen again", &["a"])];
        add_recent(&mut sections, std::iter::empty(), &none);
        assert_eq!(ids(&sections[0]), ["a"], "unchanged with nothing played");
    }

    #[test]
    fn listen_again_leaves_out_hidden_tiles() {
        let played = ["x", "h", "y", "z"].map(track);
        let hidden = HashSet::from([("song", "h".to_owned())]);

        let mut kept = vec![shelf(LISTEN_AGAIN, &["a", "h", "b", "c", "d"])];
        add_recent(&mut kept, played.iter(), &hidden);
        assert_eq!(
            ids(&kept[0]),
            ["a", "b", "c", "x", "y"],
            "hidden ones stay out and a recent play fills the gap"
        );

        let mut rebuilt = vec![shelf(LISTEN_AGAIN, &["h"]), shelf("Mixed for you", &["m"])];
        add_recent(&mut rebuilt, played.iter(), &hidden);
        assert_eq!(rebuilt.len(), 2);
        assert_eq!(rebuilt[0].title(), LISTEN_AGAIN);
        assert_eq!(
            ids(&rebuilt[0]),
            ["x", "y", "z"],
            "every tile hidden so recent plays rebuild the shelf"
        );
        assert_eq!(ids(&rebuilt[1]), ["m"]);

        let mut dropped = vec![shelf(LISTEN_AGAIN, &["h"])];
        add_recent(&mut dropped, std::iter::empty(), &hidden);
        assert!(dropped.is_empty(), "shelf disappears when nothing is left");
    }

    #[test]
    fn listen_again_skips_hidden_recent_plays() {
        let hidden = HashSet::from([("song", "h".to_owned())]);

        let mut existing = vec![shelf(LISTEN_AGAIN, &["a", "b", "c", "d", "e"])];
        let recent = ["h", "x"].map(track);
        add_recent(&mut existing, recent.iter(), &hidden);
        assert_eq!(
            ids(&existing[0]),
            ["a", "b", "c", "x", "d"],
            "hidden recent plays never get interleaved"
        );

        let mut fallback = vec![shelf("Quick picks", &["q"])];
        let recent = ["h", "r1", "r2", "r3", "r4", "r5"].map(track);
        add_recent(&mut fallback, recent.iter(), &hidden);
        assert_eq!(fallback[0].title(), LISTEN_AGAIN);
        assert_eq!(
            ids(&fallback[0]),
            ["r1", "r2", "r3", "r4", "r5"],
            "hidden recent plays are filtered before taking RECENT"
        );

        let mut only_hidden = vec![shelf("Quick picks", &["q"])];
        let recent = [track("h")];
        add_recent(&mut only_hidden, recent.iter(), &hidden);
        assert_eq!(
            titles(&only_hidden),
            ["Quick picks"],
            "no shelf is created when every recent play is hidden"
        );

        let album_only = HashSet::from([("album", "h".to_owned())]);
        let mut other_kind = vec![shelf("Quick picks", &["q"])];
        add_recent(&mut other_kind, recent.iter(), &album_only);
        assert_eq!(
            ids(&other_kind[0]),
            ["h"],
            "an album hidden by ID leaves its song"
        );

        let mut all_hidden = vec![shelf(LISTEN_AGAIN, &["h"])];
        add_recent(&mut all_hidden, recent.iter(), &hidden);
        assert!(
            all_hidden.is_empty(),
            "shelf drops when both feed cards and recent plays are hidden"
        );

        // Large hidden sets switch to borrowed HashSet lookup without per-card clones.
        let mut many_hidden: HashSet<(&'static str, String)> =
            (0..12).map(|i| ("song", format!("h{i}"))).collect();
        many_hidden.insert(("song", "h".to_owned()));
        let recent = ["h", "h5", "x"].map(track);
        let mut large = vec![shelf(LISTEN_AGAIN, &["a", "h", "h3", "b"])];
        add_recent(&mut large, recent.iter(), &many_hidden);
        assert_eq!(ids(&large[0]), ["a", "b", "x"]);
    }
}
