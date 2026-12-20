//! Resolves stream URLs from YouTube's player endpoint, asking as clients that
//! get plain, unscrambled URLs. They are tried in order, as YouTube tends to
//! break one client at a time. Premium streams go through `premium`.

mod head;
#[cfg(windows)]
#[path = "po_token_windows.rs"]
pub(crate) mod po_token;

#[cfg(not(windows))]
#[path = "po_token_linux.rs"]
pub(crate) mod po_token;
pub mod premium;
pub(crate) mod response;
pub mod sabr;

use std::{
    future::Future,
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::task::JoinSet;

pub use head::warm;
#[cfg(test)]
pub(crate) use head::{HEAD_LEN, next_ranged_redirect};
pub(crate) use head::{query_ranged_url, send_query_ranged, strip_raw_query_param};
pub(crate) use response::{Format, PlayerResponse, best_audio, best_audio_where, parse_response};
use response::{parse, same_format};

use crate::http::FetchError;

/// A client YouTube hands plain URLs to.
pub(crate) struct Client {
    pub(crate) name: &'static str,
    id: &'static str,
    version: &'static str,
    origin: &'static str,
    user_agent: &'static str,
    device_make: &'static str,
    device_model: &'static str,
    os_name: &'static str,
    os_version: &'static str,
    is_lesser: bool,
}

/// Clients googlevideo serves past the first megabyte without a PO token.
pub(crate) const CLIENTS: &[Client] = &[
    Client {
        name: "VISIONOS",
        id: "101",
        version: "1.02",
        origin: "https://music.youtube.com",
        user_agent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 \
            (KHTML, like Gecko) Version/26.0 Safari/605.1.15",
        device_make: "Apple",
        device_model: "RealityDevice17,1",
        os_name: "visionOS",
        os_version: "26.5.23O471",
        is_lesser: false,
    },
    Client {
        name: "IOS_PRODUCER",
        id: "92",
        version: "0.147.945",
        origin: "https://www.youtube.com",
        user_agent: "com.google.ios.youtubeproducer/0.147.945 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)",
        device_make: "Apple",
        device_model: "iPhone16,2",
        os_name: "iPhone",
        os_version: "18.3.2.22D82",
        is_lesser: true,
    },
];

pub const CLIENT_COUNT: usize = CLIENTS.len();
pub(crate) const TOKEN_CLIENT: &str = "WEB_REMIX";
/// How long the newest client asked may stay silent before hedging to the next.
const HEDGE_AFTER: Duration = Duration::from_secs(1);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Indices in `CLIENTS` whose URLs googlevideo cuts off past the first
/// megabyte, as where it wants a PO token, refused longest ago first.
static CUT_OFF: Mutex<Vec<usize>> = Mutex::new(Vec::new());
/// Set when the token path wins after open clients fail, asking it first for 10 min.
static TOKEN_FIRST_SINCE: Mutex<Option<Instant>> = Mutex::new(None);

/// Asks `client` last for the rest of the session, or drops PO tokens for `WEB_REMIX`.
pub fn cut_off(client: &str) {
    if client == TOKEN_CLIENT {
        po_token::discard();
        premium::suspect_player();
        return;
    }
    let Some(i) = CLIENTS.iter().position(|c| c.name == client) else {
        return;
    };
    let (newly, all_open_cut) = {
        let mut cut = lock(&CUT_OFF);
        let newly = mark(&mut cut, i);
        let all_open_cut =
            (0..CLIENTS.len()).all(|idx| cut.contains(&idx) || CLIENTS[idx].is_lesser);
        (newly, all_open_cut)
    };
    if newly {
        log::warn!("{client} streams are cut off here; asking other clients first from now on");
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                let _ = premium::cached_player(false).await;
                if all_open_cut {
                    po_token::prepare();
                }
            });
        }
    }
}

pub fn is_cut_off(client: &str) -> bool {
    let cut = lock(&CUT_OFF);
    CLIENTS
        .iter()
        .position(|c| c.name == client)
        .is_some_and(|i| cut.contains(&i))
}

/// Moves client `i` to the back of `cut`, returning whether it is new there.
fn mark(cut: &mut Vec<usize>, i: usize) -> bool {
    let new = !cut.contains(&i);
    cut.retain(|&c| c != i);
    cut.push(i);
    new
}

/// When each client's player request last failed for a song a later client
/// then played: it is asked after the rest for `DEMOTED_FOR`, rather than
/// costing every song a round trip.
static FAILED: Mutex<[Option<Instant>; CLIENT_COUNT]> = Mutex::new([None; CLIENT_COUNT]);
const DEMOTED_FOR: Duration = Duration::from_secs(10 * 60);

/// After a pass that `played` with one client, demotes the clients before it
/// whose request failed, and not it.
fn demote(failed: &mut [Option<Instant>], failing: &[usize], played: usize, now: Instant) {
    for &i in failing {
        failed[i] = Some(now);
    }
    failed[played] = None;
}

/// Fixed-capacity stack slice of client indices, avoiding heap allocation in `split()`.
#[derive(Debug, Clone, Copy)]
struct ClientList {
    items: [usize; CLIENT_COUNT],
    len: usize,
}

impl ClientList {
    const fn new() -> Self {
        Self {
            items: [0; CLIENT_COUNT],
            len: 0,
        }
    }

    fn push(&mut self, index: usize) {
        if self.len < CLIENT_COUNT {
            self.items[self.len] = index;
            self.len += 1;
        }
    }

    fn as_slice(&self) -> &[usize] {
        &self.items[..self.len]
    }
}

impl std::ops::Deref for ClientList {
    type Target = [usize];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

#[cfg(test)]
impl<const N: usize> PartialEq<[usize; N]> for ClientList {
    fn eq(&self, other: &[usize; N]) -> bool {
        self.as_slice() == other.as_slice()
    }
}

/// Indices of the clients not cut off, then those that are, as one may
/// still resolve a song the others refuse; a download walking on from
/// refusal to refusal reaches each before coming back to any. Of those not
/// cut off, ones `failed` lately go after the rest, failed longest ago first.
fn clients(cut: &[usize], failed: &[Option<Instant>], now: Instant) -> [usize; CLIENT_COUNT] {
    let demoted =
        |&i: &usize| failed[i].filter(|&at| now.saturating_duration_since(at) < DEMOTED_FOR);
    let mut out = [0usize; CLIENT_COUNT];
    let mut len = 0;
    for i in 0..CLIENT_COUNT {
        if !cut.contains(&i) {
            out[len] = i;
            len += 1;
        }
    }
    // Stable, and `None` first, so the rest keep their order.
    out[..len].sort_by_key(demoted);
    for &c in cut {
        if len < CLIENT_COUNT {
            out[len] = c;
            len += 1;
        }
    }
    out
}

/// Splits `order` into open full-quality clients before the token path, and
/// lesser or cut-off clients asked after it.
fn split(order: &[usize], cut: &[usize]) -> (ClientList, ClientList) {
    let mut open = ClientList::new();
    let mut later = ClientList::new();
    for &i in order {
        if cut.contains(&i) || CLIENTS[i].is_lesser {
            later.push(i);
        } else {
            open.push(i);
        }
    }
    (open, later)
}

/// Songs YouTube refused for good lately, failed at once rather than asking
/// every client again.
static REFUSED: Mutex<Refused> = Mutex::new(Refused {
    songs: Vec::new(),
    epoch: 0,
});
const REFUSED_FOR: Duration = Duration::from_secs(60 * 60);
const REFUSED_LIMIT: usize = 100;

struct Refused {
    /// Song, YouTube's reason and when, oldest first.
    songs: Vec<(String, String, Instant)>,
    /// Bumped per account, so a refusal asked as the last one is dropped.
    epoch: u64,
}

impl Refused {
    fn reason(&self, id: &str, now: Instant) -> Option<&str> {
        (self.songs.iter())
            .find(|(song, _, at)| song == id && now.saturating_duration_since(*at) < REFUSED_FOR)
            .map(|(_, reason, _)| reason.as_str())
    }

    /// Drops those expired, then the oldest when full.
    fn insert(&mut self, id: &str, reason: &str, now: Instant) {
        self.songs
            .retain(|(song, _, at)| song != id && now.saturating_duration_since(*at) < REFUSED_FOR);
        if self.songs.len() >= REFUSED_LIMIT {
            self.songs.remove(0);
        }
        self.songs.push((id.to_owned(), reason.to_owned(), now));
    }

    fn forget(&mut self, id: &str) {
        self.songs.retain(|(song, ..)| song != id);
    }

    fn clear(&mut self) {
        self.songs.clear();
        self.epoch += 1;
    }
}

/// YouTube's reason if `video_id` was refused, else the epoch for `refuse`.
pub fn refusal(video_id: &str) -> Result<u64, String> {
    let refused = lock(&REFUSED);
    match refused.reason(video_id, Instant::now()) {
        Some(reason) => Err(reason.to_owned()),
        None => Ok(refused.epoch),
    }
}

/// Keeps a refusal, unless the account changed since `epoch`.
pub fn refuse(video_id: &str, reason: &str, epoch: u64) {
    let mut refused = lock(&REFUSED);
    if refused.epoch == epoch {
        refused.insert(video_id, reason, Instant::now());
    }
}

/// So a song chosen gets a real try.
pub fn forget_refusal(video_id: &str) {
    lock(&REFUSED).forget(video_id);
}

/// For another account, which YouTube may refuse less.
pub fn forget_refusals() {
    lock(&REFUSED).clear();
}

/// Saved with a download without what only streaming needs, so it plays
/// from the file as it was resolved.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResolvedStream {
    #[serde(skip)]
    pub url: String,
    pub size: u64,
    pub mime: String,
    #[serde(skip)]
    pub headers: Vec<(String, String)>,
    pub codec: String,
    pub bitrate_kbps: f64,
    pub duration: Option<f64>,
    pub loudness_db: Option<f32>,
    /// True once shifted to `-14 LKFS`, `None` for legacy cached/downloaded sidecars.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub levelled: Option<bool>,
    /// Not set for free formats the web client gives a Premium account, nor
    /// for a file, which has nothing to retry.
    #[serde(skip)]
    pub premium: bool,
    /// YouTube's format number: 774 and 141 are the Premium ones.
    pub itag: u32,
    /// The file it plays from instead, downloaded or the user's own.
    #[serde(skip)]
    pub file: Option<std::path::PathBuf>,
    /// The client it came from, if one.
    #[serde(skip)]
    pub client: Option<&'static str>,
    /// The web client the Premium path used, kept apart from `client` so cut-offs ignore it.
    #[serde(skip)]
    pub web_client: Option<&'static str>,
    /// Its first bytes, once `warm` has them, for its download to start from.
    #[serde(skip)]
    pub head: Arc<OnceLock<Vec<u8>>>,
    /// Learned 302 redirect target base URL from `warm`, skipping a redirect hop on download.
    #[serde(skip)]
    pub redirected_url: Arc<OnceLock<String>>,
    /// The quality it was resolved at and whether the Premium path settled
    /// it, which a copy kept to play again is filed under.
    #[serde(skip)]
    pub asked: Option<(crate::settings::Quality, bool)>,
    /// SABR format metadata when YouTube offered no direct URL; never persisted.
    #[serde(skip)]
    pub sabr: Option<Box<sabr::SabrDetails>>,
}

impl ResolvedStream {
    /// Loudness against `-14 LKFS`, shifting legacy Premium sidecars up by `+7 dB`.
    pub fn levelled_loudness_db(&self) -> Option<f32> {
        let legacy_web =
            self.levelled.is_none() && (self.premium || premium::is_premium_itag(self.itag));
        if legacy_web {
            self.loudness_db.map(|db| db + 7.0)
        } else {
            self.loudness_db
        }
    }

    /// Whether this stream came from a lower-quality fallback client (e.g. AAC-only).
    pub fn is_lesser(&self) -> bool {
        self.client
            .is_some_and(|name| CLIENTS.iter().any(|c| c.name == name && c.is_lesser))
    }

    pub fn serving_client(&self) -> Option<&'static str> {
        self.client.or(self.web_client)
    }

    /// Last-modified timestamp from SABR metadata or the URL's `lmt` query parameter.
    pub fn last_modified(&self) -> Option<u64> {
        if let Some(sabr) = &self.sabr {
            return Some(sabr.last_modified);
        }
        let (_, query) = self.url.split_once('?')?;
        let query = query.split('#').next().unwrap_or(query);
        query
            .split('&')
            .find_map(|pair| pair.strip_prefix("lmt="))
            .and_then(|v| v.parse().ok())
    }
}

/// With `itag`, that format only, so a download can carry on from another
/// client's URL. Stages: open plain clients -> PO token path -> lesser/cut-off.
pub async fn resolve(
    video_id: &str,
    visitor_data: &str,
    max_kbps: Option<u64>,
    itag: Option<u32>,
) -> Result<ResolvedStream, FetchError> {
    resolve_inner(video_id, visitor_data, max_kbps, itag, true).await
}

// Speculative hover resolve that skips BotGuard unless a token or minter is already warm.
pub(crate) async fn resolve_speculative(
    video_id: &str,
    visitor_data: &str,
    max_kbps: Option<u64>,
    itag: Option<u32>,
) -> Result<ResolvedStream, FetchError> {
    resolve_inner(video_id, visitor_data, max_kbps, itag, false).await
}

async fn resolve_inner(
    video_id: &str,
    visitor_data: &str,
    max_kbps: Option<u64>,
    itag: Option<u32>,
    cold_botguard: bool,
) -> Result<ResolvedStream, FetchError> {
    let now = Instant::now();
    let (open, later) = {
        let cut = lock(&CUT_OFF);
        let failed = lock(&FAILED);
        let order = clients(&cut, &*failed, now);
        split(&order, &cut)
    };
    let can_token = cold_botguard || po_token::ready_for(video_id).await;
    let token_first = can_token
        && lock(&TOKEN_FIRST_SINCE)
            .is_some_and(|since| now.saturating_duration_since(since) < DEMOTED_FOR);
    let outcome = in_stages(
        &open,
        &later,
        token_first,
        |group| async move {
            let (stream, failing) = first_stream(group, HEDGE_AFTER, |i| {
                let video_id = video_id.to_owned();
                let visitor = visitor_data.to_owned();
                async move { resolve_with(&CLIENTS[i], &video_id, &visitor, max_kbps, itag).await }
            })
            .await?;
            if let Some(failing) = failing
                && let Some(played) = stream
                    .client
                    .and_then(|name| CLIENTS.iter().position(|c| c.name == name))
            {
                log::info!(
                    "{video_id}: the {} client served the stream",
                    CLIENTS[played].name
                );
                demote(&mut *lock(&FAILED), &failing, played, Instant::now());
            }
            Ok(stream)
        },
        || async move {
            if !can_token {
                return Err(FetchError::from("no playable audio stream"));
            }
            resolve_token_inner(video_id, visitor_data, max_kbps, itag, false, cold_botguard).await
        },
    )
    .await?;
    if cold_botguard {
        match outcome.token_first {
            Some(true) => *lock(&TOKEN_FIRST_SINCE) = Some(Instant::now()),
            Some(false) => *lock(&TOKEN_FIRST_SINCE) = None,
            None => {}
        }
    }
    Ok(outcome.stream)
}

struct StageOutcome {
    stream: ResolvedStream,
    /// `Some(true)` sets `TOKEN_FIRST_SINCE`, `Some(false)` clears it.
    token_first: Option<bool>,
}

/// Runs `open` -> `token` -> `later` (or `token` -> `open` -> `later` while `token_first`).
async fn in_stages<'a, Ask, AskFut, Tok, TokFut>(
    open: &'a [usize],
    later: &'a [usize],
    token_first: bool,
    mut ask: Ask,
    mut token: Tok,
) -> Result<StageOutcome, FetchError>
where
    Ask: FnMut(&'a [usize]) -> AskFut,
    AskFut: Future<Output = Result<ResolvedStream, FetchError>>,
    Tok: FnMut() -> TokFut,
    TokFut: Future<Output = Result<ResolvedStream, FetchError>>,
{
    let mut client_errors = Vec::new();
    let mut token_internal_failure: Option<FetchError> = None;
    if !token_first && !open.is_empty() {
        match ask(open).await {
            Ok(stream) => {
                return Ok(StageOutcome {
                    stream,
                    token_first: None,
                });
            }
            Err(e) if e.offline => return Err(e),
            Err(e) => client_errors.push(e),
        }
    }
    match token().await {
        Ok(stream) => {
            return Ok(StageOutcome {
                stream,
                token_first: (!token_first && !open.is_empty()).then_some(true),
            });
        }
        Err(e) if e.offline => return Err(e),
        Err(e) => {
            log::info!("token path failed: {e}");
            // Keep non-lasting token-path errors separate so they never mask unanimous client refusals.
            if e.lasting {
                client_errors.push(e);
            } else {
                token_internal_failure = Some(e);
            }
        }
    }
    if token_first && !open.is_empty() {
        match ask(open).await {
            Ok(stream) => {
                return Ok(StageOutcome {
                    stream,
                    token_first: Some(false),
                });
            }
            Err(e) if e.offline => return Err(e),
            Err(e) => client_errors.push(e),
        }
    }
    if !later.is_empty() {
        match ask(later).await {
            Ok(stream) => {
                return Ok(StageOutcome {
                    stream,
                    token_first: None,
                });
            }
            Err(e) => client_errors.push(e),
        }
    }
    if !client_errors.is_empty() {
        Err(combine_errors(&client_errors))
    } else {
        Err(token_internal_failure.unwrap_or_else(|| "no clients".into()))
    }
}

/// Races clients in `order`, starting the next after `hedge_after` silence or
/// failure while keeping earlier slow clients in flight.
async fn first_stream<F, Fut>(
    order: &[usize],
    hedge_after: Duration,
    mut ask: F,
) -> Result<(ResolvedStream, Option<Vec<usize>>), FetchError>
where
    F: FnMut(usize) -> Fut,
    Fut: Future<Output = Result<Result<ResolvedStream, FetchError>, FetchError>> + Send + 'static,
{
    enum Event {
        Answered(usize, Box<Result<ResolvedStream, FetchError>>, bool),
        Silent(usize),
    }

    if order.is_empty() {
        return Err("no clients".into());
    }
    if order.len() == 1 {
        return match ask(order[0]).await {
            Ok(Ok(stream)) => Ok((stream, None)),
            Ok(Err(err)) | Err(err) => Err(err),
        };
    }
    let mut misses: Vec<Option<(FetchError, bool)>> = vec![None; order.len()];
    let mut tasks: JoinSet<Event> = JoinSet::new();
    let mut asked = 0usize;
    let mut answered = 0usize;
    let mut ask_next = true;

    loop {
        if ask_next && asked < order.len() {
            let pos = asked;
            let client = order[pos];
            let fut = ask(client);
            tasks.spawn(async move {
                let result = fut.await;
                let failed = result.is_err();
                Event::Answered(pos, Box::new(result.flatten()), failed)
            });
            if pos + 1 < order.len() {
                tasks.spawn(async move {
                    tokio::time::sleep(hedge_after).await;
                    Event::Silent(pos)
                });
            }
            asked += 1;
            ask_next = false;
        }
        if answered >= asked {
            break;
        }
        let Some(joined) = tasks.join_next().await else {
            break;
        };
        let Ok(event) = joined else {
            answered += 1;
            ask_next = true;
            continue;
        };
        match event {
            Event::Silent(pos) => {
                if pos + 1 == asked {
                    ask_next = true;
                }
            }
            Event::Answered(winner, result, request_failed) => match *result {
                Ok(stream) => {
                    tasks.abort_all();
                    let failing: Vec<usize> = (0..order.len())
                        .filter(|&pos| match &misses[pos] {
                            Some((_, request_failed)) => *request_failed,
                            None => pos < winner,
                        })
                        .map(|pos| order[pos])
                        .collect();
                    let demoted = (winner > 0 || !failing.is_empty()).then_some(failing);
                    return Ok((stream, demoted));
                }
                Err(err) => {
                    misses[winner] = Some((err, request_failed));
                    answered += 1;
                    if winner + 1 == asked {
                        ask_next = true;
                    }
                }
            },
        }
    }
    let errors: Vec<FetchError> = misses.into_iter().flatten().map(|(e, _)| e).collect();
    Err(combine_errors(&errors))
}

/// Preserves original client order; an HTTP answer beats a network drop, and
/// `lasting` holds only when every client refused for good.
fn combine_errors(errors: &[FetchError]) -> FetchError {
    if errors.is_empty() {
        return "no clients".into();
    }
    let all_offline = errors.iter().all(|e| e.offline);
    let all_lasting = errors.iter().all(|e| e.lasting);
    let chosen = errors.iter().find(|e| !e.offline).unwrap_or(&errors[0]);
    FetchError {
        message: chosen.message.clone(),
        offline: all_offline,
        lasting: all_lasting,
    }
}

struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn botguard_error(error: po_token::BotGuardError) -> FetchError {
    if error.is_offline() {
        FetchError {
            message: error.to_string(),
            offline: true,
            lasting: false,
        }
    } else {
        FetchError::from("no playable audio stream")
    }
}

/// Signed-out `WEB_REMIX` player + concurrent BotGuard PO token, always as a
/// SABR stream at any bitrate.
pub(crate) async fn resolve_token(
    video_id: &str,
    visitor_data: &str,
    itag: Option<u32>,
) -> Result<ResolvedStream, FetchError> {
    resolve_token_inner(video_id, visitor_data, None, itag, true, true).await
}

async fn resolve_token_inner(
    video_id: &str,
    visitor_data: &str,
    max_kbps: Option<u64>,
    itag: Option<u32>,
    sabr_only: bool,
    cold_botguard: bool,
) -> Result<ResolvedStream, FetchError> {
    if !cold_botguard && !po_token::ready_for(video_id).await {
        return Err(FetchError::from("no playable audio stream"));
    }
    po_token::available(Some(video_id))
        .await
        .map_err(botguard_error)?;
    // Mint in the background so a fast player error returns without waiting 30 s.
    let token_id = video_id.to_owned();
    let mut token_task = AbortOnDrop(tokio::spawn(async move {
        if cold_botguard {
            po_token::token(&token_id).await
        } else {
            po_token::warm_token(&token_id).await
        }
    }));
    let player = premium::cached_player(false).await?;
    let response = premium::web_remix_player(video_id, visitor_data, player.sts).await?;
    let sabr_config = response.sabr_config();
    let over_sabr = response.sabr_address().is_some() && sabr_config.is_some();
    let chosen = match itag {
        Some(itag) => same_format(response.audio_formats(), itag, |f| over_sabr || f.has_url()),
        None => best_audio(response.audio_formats(), max_kbps, over_sabr),
    }
    .ok_or("no playable audio stream")?;

    if !sabr_only && chosen.has_url() {
        let (unscrambled, token_res) = tokio::join!(
            premium::unscramble_async(chosen, &player),
            &mut token_task.0
        );
        let token = token_res
            .map_err(|_| FetchError::from("no playable audio stream"))?
            .map_err(botguard_error)?;
        let unscrambled = unscrambled.inspect_err(|_| premium::suspect_player())?;
        let url = add_po_token(&unscrambled, &token.value)?;
        let mut stream = response.stream(chosen, url, &token.user_agent, false);
        stream.client = Some(TOKEN_CLIENT);
        return Ok(stream);
    }

    let address = response.sabr_address().ok_or("no playable audio stream")?;
    let config = sabr_config.ok_or("no playable audio stream")?;
    let last_modified = chosen.last_modified().ok_or("no playable audio stream")?;
    let duration_ms = chosen.duration_ms().ok_or("no playable audio stream")?;
    if chosen.content_length().is_none_or(|n| n == 0) {
        return Err("no playable audio stream".into());
    }
    let (url_res, token_res) = tokio::join!(
        premium::unscramble_url_async(address, None, &player),
        &mut token_task.0
    );
    let token = token_res
        .map_err(|_| FetchError::from("no playable audio stream"))?
        .map_err(botguard_error)?;
    let url = url_res.inspect_err(|_| premium::suspect_player())?;
    let mut stream = response.stream(chosen, url, &token.user_agent, false);
    stream.client = Some(TOKEN_CLIENT);
    stream.sabr = Some(Box::new(sabr::SabrDetails {
        video_id: video_id.to_owned(),
        last_modified,
        xtags: chosen.xtags.clone(),
        config,
        duration_ms,
    }));
    Ok(stream)
}

/// Appends `&pot=` to a raw URL without re-encoding signed query parameters.
fn add_po_token(url: &str, token: &str) -> Result<String, FetchError> {
    let encoded = crate::http::percent_encode(token);
    let out = crate::http::set_raw_query_param(url, "pot", &encoded);
    if !crate::http::allowed(&out) {
        return Err("no playable audio stream".into());
    }
    Ok(out)
}

fn player_body(client: &Client, video_id: &str, visitor_data: &str) -> serde_json::Value {
    json!({
        "context": {
            "client": {
                "clientName": client.name,
                "clientVersion": client.version,
                "deviceMake": client.device_make,
                "deviceModel": client.device_model,
                "userAgent": client.user_agent,
                "osName": client.os_name,
                "osVersion": client.os_version,
                "hl": "en",
                "visitorData": visitor_data,
            }
        },
        "videoId": video_id,
        "contentCheckOk": true,
        "racyCheckOk": true,
    })
}

fn plain_player_request(
    client: &Client,
    video_id: &str,
    visitor_data: &str,
    field_mask: &str,
) -> reqwest::RequestBuilder {
    let body = player_body(client, video_id, visitor_data);
    post_json(
        player_post(
            client.origin,
            client.user_agent,
            (client.id, client.version),
            visitor_data,
            field_mask,
        ),
        &body,
    )
}

/// Serialises a `/player` JSON body, gzip-compressing it when doing so saves wire bytes.
pub(crate) fn post_json(
    request: reqwest::RequestBuilder,
    body: &serde_json::Value,
) -> reqwest::RequestBuilder {
    let raw = body.to_string();
    match crate::http::gzip_body(raw.as_bytes()) {
        Some(gz) => request
            .header(reqwest::header::CONTENT_ENCODING, "gzip")
            .body(gz),
        None => request.body(raw),
    }
}

/// Signed out, so the caption list never depends on the account.
fn caption_tracks_request(video_id: &str, visitor_data: &str) -> reqwest::RequestBuilder {
    plain_player_request(
        &CLIENTS[0],
        video_id,
        visitor_data,
        response::CAPTION_TRACKS_FIELD_MASK,
    )
}

/// Fetches only a video's caption tracks, with no retries.
pub(crate) async fn caption_tracks_json(
    video_id: &str,
    visitor_data: &str,
) -> Result<String, FetchError> {
    let req = caption_tracks_request(video_id, visitor_data);
    crate::http::text(req, "caption tracks request failed").await
}

/// Fetches only YouTube's `-14 LKFS` loudness for `video_id`, skipping formats.
pub async fn loudness(video_id: &str, visitor_data: &str) -> Result<Option<f32>, FetchError> {
    let client = {
        let cut = lock(&CUT_OFF);
        let failed = lock(&FAILED);
        let order = clients(&cut, &*failed, Instant::now());
        let (open, _) = split(&order, &cut);
        &CLIENTS[open.first().copied().unwrap_or(0)]
    };
    let req = plain_player_request(
        client,
        video_id,
        visitor_data,
        response::LOUDNESS_FIELD_MASK,
    );
    let text = crate::http::text(req, "loudness request failed").await?;
    Ok(response::parse_loudness(&text))
}

/// Drops the warmed QuickJS solver context when paused or minimised.
pub fn evict_solver() {
    premium::evict_solver();
}

// Closes the idle BotGuard WebView2 minter while keeping minted PO tokens.
pub fn evict_po_tokens() {
    po_token::evict();
}

// Drops the cached trimmed player so it reloads lazily from disk when needed.
pub fn evict_player() {
    premium::Player::evict_cache();
}

/// `Err` when the request failed, `Ok(Err)` when its answer had no stream.
pub(crate) async fn resolve_with(
    client: &Client,
    video_id: &str,
    visitor_data: &str,
    max_kbps: Option<u64>,
    itag: Option<u32>,
) -> Result<Result<ResolvedStream, FetchError>, FetchError> {
    let req = plain_player_request(client, video_id, visitor_data, response::PLAIN_FIELD_MASK);
    let text = crate::http::text(req, "player request failed").await?;
    Ok(
        parse(&text, client.user_agent, max_kbps, itag).map(|stream| ResolvedStream {
            client: Some(client.name),
            ..stream
        }),
    )
}

/// A player request from `origin` as the client numbered and versioned by
/// `client`, as innertube wants it.
fn player_post(
    origin: &str,
    user_agent: &str,
    (id, version): (&str, &str),
    visitor_data: &str,
    field_mask: &str,
) -> reqwest::RequestBuilder {
    crate::http::client()
        .post(format!("{origin}/youtubei/v1/player?prettyPrint=false"))
        .header(reqwest::header::USER_AGENT, user_agent)
        .header("Content-Type", "application/json")
        .header("Origin", origin)
        .header("X-YouTube-Client-Name", id)
        .header("X-YouTube-Client-Version", version)
        .header("X-Goog-Visitor-Id", visitor_data)
        .header("X-Goog-FieldMask", field_mask)
}

#[cfg(test)]
mod tests {
    use super::head::first_bytes;
    use super::*;

    // standard Chromecast receiver agent used to check plain stream delivery
    const CAST_RECEIVER_AGENT: &str = "Mozilla/5.0 (X11; Linux aarch64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36 CrKey/1.56.500000";

    #[test]
    fn asks_cut_off_clients_last_and_splits_lesser_after_token_path() {
        let names = |cut: &[usize]| {
            clients(cut, &[None; CLIENT_COUNT], Instant::now())
                .iter()
                .map(|&i| CLIENTS[i].name)
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&[]), ["VISIONOS", "IOS_PRODUCER"]);
        assert_eq!(names(&[0]), ["IOS_PRODUCER", "VISIONOS"]);
        assert_eq!(CLIENTS[0].origin, "https://music.youtube.com");
        assert_eq!(CLIENTS[1].origin, "https://www.youtube.com");

        let mut cut = vec![1];
        assert!(mark(&mut cut, 0));
        assert_eq!(names(&cut), ["IOS_PRODUCER", "VISIONOS"]);
        assert!(!mark(&mut cut, 1), "already marked");
        assert_eq!(cut, [0, 1], "now refused last");

        let order = clients(&[], &[None; CLIENT_COUNT], Instant::now());
        let (open, later) = split(&order, &[]);
        assert_eq!(open, [0]);
        assert_eq!(later, [1]);

        let (open, later) = split(&clients(&[0], &[None; CLIENT_COUNT], Instant::now()), &[0]);
        assert!(open.is_empty());
        assert_eq!(later, [1, 0], "non-cut lesser before cut-off");

        let lesser = ResolvedStream {
            client: Some("IOS_PRODUCER"),
            ..Default::default()
        };
        let regular = ResolvedStream {
            client: Some("VISIONOS"),
            ..Default::default()
        };
        assert!(lesser.is_lesser());
        assert!(!regular.is_lesser());
    }

    #[test]
    fn asks_clients_that_failed_after_the_rest_for_a_while() {
        let t = Instant::now();
        let minute = Duration::from_secs(60);
        let names = |cut: &[usize], failed: [Option<Instant>; CLIENT_COUNT], now| {
            clients(cut, &failed, now)
                .iter()
                .map(|&i| CLIENTS[i].name)
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&[], [Some(t), None], t), ["IOS_PRODUCER", "VISIONOS"]);
        assert_eq!(
            names(&[], [Some(t), Some(t + minute)], t + minute),
            ["VISIONOS", "IOS_PRODUCER"],
            "failed longest ago first"
        );
        assert_eq!(
            names(&[], [Some(t), None], t + DEMOTED_FOR),
            ["VISIONOS", "IOS_PRODUCER"],
            "for a while only"
        );
        assert_eq!(
            names(&[1], [Some(t), None], t),
            ["VISIONOS", "IOS_PRODUCER"],
            "cut-off clients stay last"
        );

        let mut failed = [None, Some(t)];
        demote(&mut failed, &[0], 1, t + minute);
        assert_eq!(
            failed,
            [Some(t + minute), None],
            "the one that played is not demoted"
        );
    }

    #[test]
    fn shifts_only_legacy_premium_loudness() {
        let legacy_premium = ResolvedStream {
            loudness_db: Some(-3.0),
            premium: true,
            levelled: None,
            ..Default::default()
        };
        assert_eq!(legacy_premium.levelled_loudness_db(), Some(4.0));

        // Deserialised legacy sidecars lose `premium` (#[serde(skip)]) but keep `itag`.
        let legacy_sidecar = ResolvedStream {
            loudness_db: Some(-3.0),
            itag: 774,
            premium: false,
            levelled: None,
            ..Default::default()
        };
        assert_eq!(legacy_sidecar.levelled_loudness_db(), Some(4.0));

        let legacy_plain = ResolvedStream {
            loudness_db: Some(-3.0),
            itag: 251,
            premium: false,
            levelled: None,
            ..Default::default()
        };
        assert_eq!(legacy_plain.levelled_loudness_db(), Some(-3.0));

        let already_levelled = ResolvedStream {
            loudness_db: Some(4.0),
            itag: 774,
            premium: true,
            levelled: Some(true),
            ..Default::default()
        };
        assert_eq!(already_levelled.levelled_loudness_db(), Some(4.0));
    }

    #[test]
    fn hedges_after_silence_and_demotes_only_failed_or_silent_clients() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let stream_for = |client: &'static str| ResolvedStream {
            client: Some(client),
            ..Default::default()
        };

        // silent client 0 gets hedged by client 1 and demoted
        let (won, demoted) = rt
            .block_on(first_stream(
                &[0, 1],
                Duration::from_millis(10),
                |i| async move {
                    if i == 0 {
                        std::future::pending::<()>().await;
                    }
                    Ok(Ok(stream_for(CLIENTS[i].name)))
                },
            ))
            .unwrap();
        assert_eq!(won.client, Some("IOS_PRODUCER"));
        assert_eq!(demoted, Some(vec![0]));

        // late first client wins after hedged client 1 fails with a request error
        let hedged = Arc::new(tokio::sync::Notify::new());
        let (won, demoted) = rt
            .block_on(first_stream(&[0, 1], Duration::from_millis(10), |i| {
                let hedged = Arc::clone(&hedged);
                async move {
                    if i == 0 {
                        hedged.notified().await;
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        Ok(Ok(stream_for(CLIENTS[i].name)))
                    } else {
                        hedged.notify_one();
                        Err(FetchError::from("No connection."))
                    }
                }
            }))
            .unwrap();
        assert_eq!(won.client, Some("VISIONOS"));
        assert_eq!(demoted, Some(vec![1]));

        // if client 0 answers while hedged client 1 is still pending, nobody gets demoted
        let hedged = Arc::new(tokio::sync::Notify::new());
        let (won, demoted) = rt
            .block_on(first_stream(&[0, 1], Duration::from_millis(10), |i| {
                let hedged = Arc::clone(&hedged);
                async move {
                    if i == 0 {
                        hedged.notified().await;
                    } else {
                        hedged.notify_one();
                        std::future::pending::<()>().await;
                    }
                    Ok(Ok(stream_for(CLIENTS[i].name)))
                }
            }))
            .unwrap();
        assert_eq!(won.client, Some("VISIONOS"));
        assert_eq!(demoted, None);

        // a valid HTTP refusal from client 0 moves straight to client 1 without demoting it
        let (won, demoted) = rt
            .block_on(first_stream(
                &[0, 1],
                Duration::from_secs(60),
                |i| async move {
                    if i == 0 {
                        Ok(Err(FetchError::from("age restricted")))
                    } else {
                        Ok(Ok(stream_for(CLIENTS[i].name)))
                    }
                },
            ))
            .unwrap();
        assert_eq!(won.client, Some("IOS_PRODUCER"));
        assert_eq!(demoted, Some(vec![]));

        // combined errors keep original client order even if hedged client 1 refuses first
        let hedged = Arc::new(tokio::sync::Notify::new());
        let err = rt
            .block_on(first_stream(&[0, 1], Duration::from_millis(10), |i| {
                let hedged = Arc::clone(&hedged);
                async move {
                    if i == 0 {
                        hedged.notified().await;
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        Ok(Err(FetchError::from("first client refused")))
                    } else {
                        hedged.notify_one();
                        Ok(Err(FetchError::from("second client refused")))
                    }
                }
            }))
            .unwrap_err();
        assert_eq!(err.message, "first client refused");
    }

    #[test]
    fn web_client_serves_without_touching_plain_client_state() {
        let web = ResolvedStream {
            web_client: Some("WEB_REMIX"),
            ..Default::default()
        };
        assert_eq!(web.client, None);
        assert_eq!(web.serving_client(), Some("WEB_REMIX"));
        assert!(!web.is_lesser());
        assert!(!is_cut_off("WEB_REMIX"));

        let both = ResolvedStream {
            client: Some("VISIONOS"),
            web_client: Some("WEB_REMIX"),
            ..Default::default()
        };
        assert_eq!(both.serving_client(), Some("VISIONOS"));
        assert_eq!(ResolvedStream::default().serving_client(), None);

        // web_client is runtime-only and never written to sidecars
        let json = serde_json::to_string(&web).unwrap();
        assert!(!json.contains("WEB_REMIX"));
        let roundtrip: ResolvedStream = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip.web_client, None);
        assert_eq!(roundtrip.serving_client(), None);
    }

    #[test]
    fn caption_tracks_request_uses_visionos_and_captions_mask() {
        let req = caption_tracks_request("dQw4w9WgXcQ", "visitor_tok")
            .build()
            .unwrap();
        assert_eq!(req.method(), reqwest::Method::POST);
        assert_eq!(
            req.url().as_str(),
            "https://music.youtube.com/youtubei/v1/player?prettyPrint=false"
        );
        let headers = req.headers();
        assert_eq!(headers.get("x-youtube-client-name").unwrap(), CLIENTS[0].id);
        assert_eq!(
            headers.get("x-youtube-client-version").unwrap(),
            CLIENTS[0].version
        );
        assert_eq!(headers.get("x-goog-visitor-id").unwrap(), "visitor_tok");
        assert_eq!(
            headers.get("x-goog-fieldmask").unwrap(),
            response::CAPTION_TRACKS_FIELD_MASK
        );
        assert!(!headers.contains_key("cookie"));
        assert!(!headers.contains_key("authorization"));

        let bytes = req.body().and_then(reqwest::Body::as_bytes).unwrap();
        let body: serde_json::Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(body["videoId"], "dQw4w9WgXcQ");
        assert_eq!(body["contentCheckOk"].as_bool(), Some(true));
        assert_eq!(body["racyCheckOk"].as_bool(), Some(true));
        assert_eq!(body["context"]["client"]["clientName"], "VISIONOS");
        assert_eq!(body["context"]["client"]["visitorData"], "visitor_tok");
    }

    #[test]
    fn post_json_gzips_large_bodies_and_round_trips() {
        let payload = serde_json::json!({
            "videoId": "dQw4w9WgXcQ",
            "context": {
                "client": {
                    "clientName": "WEB_REMIX",
                    "visitorData": "visitor_token_".repeat(32),
                }
            },
            "playbackContext": {
                "contentPlaybackContext": {
                    "signatureTimestamp": 20000,
                }
            }
        });
        let raw = payload.to_string();
        let req = post_json(
            crate::http::client().post("https://music.youtube.com/youtubei/v1/player"),
            &payload,
        )
        .build()
        .unwrap();
        assert_eq!(req.headers().get("content-encoding").unwrap(), "gzip");
        let bytes = req.body().and_then(reqwest::Body::as_bytes).unwrap();
        assert!(bytes.len() < raw.len());
        let mut plain = String::new();
        std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(bytes), &mut plain)
            .unwrap();
        let decoded: serde_json::Value = serde_json::from_str(&plain).unwrap();
        assert_eq!(decoded, payload);
    }

    #[test]
    fn resolves_in_three_stages_with_token_first_window() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let make = |name: &'static str| ResolvedStream {
            client: Some(name),
            ..Default::default()
        };

        // Open fails (even lasting) -> token wins -> asks token first next time.
        let calls = Arc::new(Mutex::new(Vec::<&str>::new()));
        let calls_a = Arc::clone(&calls);
        let calls_t = Arc::clone(&calls);
        let out = rt
            .block_on(in_stages(
                &[0],
                &[1],
                false,
                move |group| {
                    let calls = Arc::clone(&calls_a);
                    async move {
                        calls.lock().unwrap().push(CLIENTS[group[0]].name);
                        Err(FetchError {
                            message: "unavailable".into(),
                            offline: false,
                            lasting: true,
                        })
                    }
                },
                move || {
                    let calls = Arc::clone(&calls_t);
                    async move {
                        calls.lock().unwrap().push("TOKEN");
                        Ok(make(TOKEN_CLIENT))
                    }
                },
            ))
            .unwrap();
        assert_eq!(out.stream.client, Some(TOKEN_CLIENT));
        assert_eq!(out.token_first, Some(true));
        assert_eq!(*calls.lock().unwrap(), vec!["VISIONOS", "TOKEN"]);

        // With token_first, token fails -> retries open and clears token_first.
        let calls = Arc::new(Mutex::new(Vec::<&str>::new()));
        let calls_a = Arc::clone(&calls);
        let calls_t = Arc::clone(&calls);
        let out = rt
            .block_on(in_stages(
                &[0],
                &[1],
                true,
                move |group| {
                    let calls = Arc::clone(&calls_a);
                    async move {
                        calls.lock().unwrap().push(CLIENTS[group[0]].name);
                        Ok(make(CLIENTS[group[0]].name))
                    }
                },
                move || {
                    let calls = Arc::clone(&calls_t);
                    async move {
                        calls.lock().unwrap().push("TOKEN");
                        Err(FetchError::from("token failed"))
                    }
                },
            ))
            .unwrap();
        assert_eq!(out.stream.client, Some("VISIONOS"));
        assert_eq!(out.token_first, Some(false));
        assert_eq!(*calls.lock().unwrap(), vec!["TOKEN", "VISIONOS"]);

        // Offline open short-circuits without trying token or later.
        let err = rt
            .block_on(in_stages(
                &[0],
                &[1],
                false,
                |_| async {
                    Err(FetchError {
                        message: "offline".into(),
                        offline: true,
                        lasting: false,
                    })
                },
                || async { panic!("token should not run offline") },
            ))
            .err()
            .unwrap();
        assert!(err.offline);

        // Offline token short-circuits without trying open or later.
        let err = rt
            .block_on(in_stages(
                &[0],
                &[1],
                true,
                |_| async { panic!("open/later should not run after offline token") },
                || async {
                    Err(FetchError {
                        message: "offline".into(),
                        offline: true,
                        lasting: false,
                    })
                },
            ))
            .err()
            .unwrap();
        assert!(err.offline);

        // Non-lasting token failure never masks unanimous lasting client refusals.
        let err = rt
            .block_on(in_stages(
                &[0],
                &[1],
                false,
                |_| async {
                    Err(FetchError {
                        message: "private video".into(),
                        offline: false,
                        lasting: true,
                    })
                },
                || async {
                    Err(FetchError {
                        message: "no playable audio stream".into(),
                        offline: false,
                        lasting: false,
                    })
                },
            ))
            .err()
            .unwrap();
        assert!(err.lasting);
        assert_eq!(err.message, "private video");
    }

    #[test]
    fn appends_po_token_preserving_signed_query_escaping() {
        let url = "https://rr1.googlevideo.com/videoplayback?sparams=a%2Cb&sig=x%2By%3D";
        let with_pot = add_po_token(url, "ab+cd/ef==").unwrap();
        assert_eq!(
            with_pot,
            "https://rr1.googlevideo.com/videoplayback?sparams=a%2Cb&sig=x%2By%3D&pot=ab%2Bcd%2Fef%3D%3D"
        );
        assert!(add_po_token("https://evil.example/v?a=1", "tok").is_err());
    }

    #[test]
    fn forgets_a_refusal_after_an_hour_and_the_oldest_when_full() {
        let t = Instant::now();
        let second = Duration::from_secs(1);
        let mut refused = Refused {
            songs: Vec::new(),
            epoch: 0,
        };
        refused.insert("a", "gone", t);
        assert_eq!(refused.reason("a", t + REFUSED_FOR - second), Some("gone"));
        assert_eq!(refused.reason("a", t + REFUSED_FOR), None);
        refused.insert("a", "gone", t + second);
        assert_eq!(refused.songs.len(), 1, "kept once");

        for i in 0..REFUSED_LIMIT {
            refused.insert(&i.to_string(), "gone", t + second * (i as u32 + 2));
        }
        let now = t + second * 200;
        assert_eq!(refused.reason("a", now), None, "the oldest made room");
        assert_eq!(refused.reason("0", now), Some("gone"));
        assert_eq!(refused.songs.len(), REFUSED_LIMIT);
        refused.forget("0");
        assert_eq!(refused.reason("0", now), None);
        refused.clear();
        assert!(refused.songs.is_empty() && refused.epoch == 1);
    }

    /// Checks every plain-URL client and the Premium player trim against
    /// YouTube itself; the canary workflow runs it daily.
    #[test]
    #[ignore = "talks to YouTube; run by the canary workflow"]
    fn canary_every_stream_path_still_works() {
        // Never going away.
        const VIDEO: &str = "dQw4w9WgXcQ";
        let rt = tokio::runtime::Runtime::new().expect("runtime starts");
        let failures = rt.block_on(async {
            let mut failures = Vec::new();
            let api = crate::api::Api::new();
            let visitor = match api.visitor_data(true).await {
                Ok(visitor) => visitor,
                Err(e) => return vec![format!("visitor data: {e}")],
            };
            let mut whole = 0;
            for client in CLIENTS {
                let resolved = resolve_with(client, VIDEO, &visitor, None, None).await;
                match resolved.flatten() {
                    Ok(stream) => match probe(&stream).await {
                        Ok(()) => {
                            eprint!(
                                "{}: {} {} kbps, serves bytes",
                                client.name,
                                stream.codec,
                                stream.bitrate_kbps.round()
                            );
                            // Where YouTube wants a PO token, URLs 403 after a megabyte.
                            match probe_past_head(&stream).await {
                                Ok(()) => {
                                    whole += 1;
                                    eprintln!(" past the first megabyte too");
                                }
                                Err(e) => eprintln!(", but {e} (cut off here)"),
                            }
                        }
                        Err(e) => failures.push(format!("{}: resolved but {e}", client.name)),
                    },
                    Err(e) => failures.push(format!("{}: {e}", client.name)),
                }
            }
            // Not a failure: from a datacentre's addresses YouTube may want PO
            // tokens of every client, whatever works for listeners.
            if whole == 0 {
                eprintln!("every client is cut off past the first megabyte here");
            }
            // check Cast receiver delivery too, matching datacentre cut-off tolerance at midpoint
            match resolve(VIDEO, &visitor, None, None).await {
                Ok(stream) => match probe_as_cast_receiver(&stream).await {
                    Ok((start_bytes, Ok(mid_bytes))) => eprintln!(
                        "cast receiver: 206 at bytes=0- ({start_bytes} B) and bytes={}- ({mid_bytes} B)",
                        stream.size / 2
                    ),
                    Ok((start_bytes, Err(e))) if whole == 0 => eprintln!(
                        "cast receiver: 206 at bytes=0- ({start_bytes} B), but {e} (cut off here)"
                    ),
                    Ok((_, Err(e))) | Err(e) => failures.push(format!("cast receiver: {e}")),
                },
                Err(e) => failures.push(format!("cast receiver resolve: {e}")),
            }
            match premium::load_current().await {
                Ok(player) => eprintln!("player {}: trims and solves", player.id),
                Err(e) => failures.push(format!("player: {e}")),
            }
            failures
        });
        assert!(failures.is_empty(), "\n{}", failures.join("\n"));
    }

    /// Fetches the first bytes of a stream, as a URL can resolve and still
    /// be refused by the CDN.
    async fn probe(stream: &ResolvedStream) -> Result<(), String> {
        let (url, headers) = (stream.url.clone(), stream.headers.clone());
        let bytes = tokio::task::spawn_blocking(move || first_bytes(&url, &headers))
            .await
            .map_err(|e| e.to_string())??;
        (!bytes.is_empty())
            .then_some(())
            .ok_or_else(|| "the CDN sent no bytes".to_owned())
    }

    /// Fetches a range past the first megabyte, which a cut-off URL refuses.
    async fn probe_past_head(stream: &ResolvedStream) -> Result<(), String> {
        let mut request = crate::http::blocking_client()
            .get(&stream.url)
            .header(reqwest::header::RANGE, "bytes=1048576-1114111");
        for (name, value) in &stream.headers {
            request = request.header(name, value);
        }
        let response = request
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| format!("refused past the first megabyte ({})", e.without_url()))?;
        let partial = response.status() == reqwest::StatusCode::PARTIAL_CONTENT;
        let bytes = response
            .bytes()
            .await
            .map_err(|e| e.without_url().to_string())?;
        (partial && !bytes.is_empty())
            .then_some(())
            .ok_or_else(|| "sent nothing past the first megabyte".to_owned())
    }

    // builds a bare Cast receiver range request with no client or cookie headers
    fn cast_receiver_request(url: &str, range: &str) -> reqwest::RequestBuilder {
        crate::http::blocking_client()
            .get(url)
            .header(reqwest::header::USER_AGENT, CAST_RECEIVER_AGENT)
            .header(reqwest::header::RANGE, range)
    }

    // checks one open-ended range as a Cast receiver, reading only the first chunk
    async fn probe_cast_range(url: &str, range: &str) -> Result<usize, String> {
        if !crate::http::allowed(url) {
            return Err(format!("refused off-allowlist URL for {range}"));
        }
        let mut response = cast_receiver_request(url, range)
            .send()
            .await
            .map_err(|e| format!("request failed for {range} ({})", e.without_url()))?;
        let status = response.status();
        if status != reqwest::StatusCode::PARTIAL_CONTENT {
            return Err(format!("got {status} instead of 206 for {range}"));
        }
        while let Some(bytes) = response
            .chunk()
            .await
            .map_err(|e| format!("read failed for {range} ({})", e.without_url()))?
        {
            if !bytes.is_empty() {
                return Ok(bytes.len());
            }
        }
        Err(format!("sent no bytes for {range}"))
    }

    // probes a plain stream at start and midpoint the way a Cast receiver fetches it
    async fn probe_as_cast_receiver(
        stream: &ResolvedStream,
    ) -> Result<(usize, Result<usize, String>), String> {
        if stream.sabr.is_some() {
            return Err("resolved to SABR with no plain URL".to_owned());
        }
        if stream.size < 2 {
            return Err("stream has no content length".to_owned());
        }
        let start = probe_cast_range(&stream.url, "bytes=0-").await?;
        let mid_range = format!("bytes={}-", stream.size / 2);
        let mid = probe_cast_range(&stream.url, &mid_range).await;
        Ok((start, mid))
    }

    #[test]
    fn cast_receiver_request_sets_crkey_agent_and_range_without_client_headers() {
        assert!(CAST_RECEIVER_AGENT.contains("CrKey/"));
        let url = "https://rr1.googlevideo.com/videoplayback?id=1";
        let start_req = cast_receiver_request(url, "bytes=0-").build().unwrap();
        assert_eq!(start_req.method(), reqwest::Method::GET);
        assert_eq!(start_req.url().as_str(), url);
        let headers = start_req.headers();
        assert_eq!(
            headers.get(reqwest::header::USER_AGENT).unwrap(),
            CAST_RECEIVER_AGENT
        );
        assert_eq!(headers.get(reqwest::header::RANGE).unwrap(), "bytes=0-");
        assert!(!headers.contains_key("cookie"));
        assert!(!headers.contains_key("authorization"));
        assert!(!headers.contains_key("origin"));
        assert!(!headers.contains_key("x-youtube-client-name"));

        let mid_req = cast_receiver_request(url, "bytes=1048576-")
            .build()
            .unwrap();
        assert_eq!(
            mid_req.headers().get(reqwest::header::RANGE).unwrap(),
            "bytes=1048576-"
        );
    }

    #[test]
    fn cast_receiver_probe_rejects_sabr_zero_size_and_off_allowlist_urls() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let sabr_stream = ResolvedStream {
            url: "https://rr1.googlevideo.com/videoplayback?id=1".to_owned(),
            size: 2_000_000,
            sabr: Some(Box::new(sabr::SabrDetails {
                video_id: "dQw4w9WgXcQ".to_owned(),
                last_modified: 1,
                xtags: None,
                config: vec![1, 2, 3],
                duration_ms: 212_000,
            })),
            ..Default::default()
        };
        let err = rt
            .block_on(probe_as_cast_receiver(&sabr_stream))
            .unwrap_err();
        assert!(err.contains("SABR"), "{err}");

        let empty_stream = ResolvedStream {
            url: "https://rr1.googlevideo.com/videoplayback?id=1".to_owned(),
            size: 0,
            ..Default::default()
        };
        let err = rt
            .block_on(probe_as_cast_receiver(&empty_stream))
            .unwrap_err();
        assert!(err.contains("content length"), "{err}");

        let blocked_stream = ResolvedStream {
            url: "https://example.com/audio.webm".to_owned(),
            size: 2_000_000,
            ..Default::default()
        };
        let err = rt
            .block_on(probe_as_cast_receiver(&blocked_stream))
            .unwrap_err();
        assert!(err.contains("allowlist"), "{err}");
    }

    // verifies googlevideo serves a plain URL to a Cast receiver's open-ended ranges
    #[test]
    #[ignore = "talks to YouTube; checks plain stream delivery as a Cast receiver"]
    fn live_stream_as_cast_receiver() {
        const VIDEO: &str = "dQw4w9WgXcQ";
        let rt = tokio::runtime::Runtime::new().expect("runtime starts");
        rt.block_on(async {
            let api = crate::api::Api::new();
            let visitor = api.visitor_data(true).await.expect("visitor data");
            let stream = resolve(VIDEO, &visitor, None, None)
                .await
                .expect("stream resolves");
            let (start_bytes, mid) = probe_as_cast_receiver(&stream)
                .await
                .expect("Cast receiver bytes=0- probe");
            let mid_bytes = mid.expect("Cast receiver midpoint range probe");
            eprintln!(
                "cast receiver ({}): {} {} kbps, bytes=0- ({start_bytes} B) and bytes={}- ({mid_bytes} B)",
                stream.client.unwrap_or("unknown"),
                stream.codec,
                stream.bitrate_kbps.round(),
                stream.size / 2,
            );
        });
    }
}
