//! Chooses between the Premium and the free stream for a track; what the
//! Premium path keeps across songs is in `premium_state`.

use std::{
    collections::HashMap,
    future::Future,
    rc::Rc,
    sync::{Arc, Mutex, OnceLock, PoisonError},
    time::Instant,
};

use tokio::sync::watch;

use super::premium_state::{
    PREMIUM_NO, PREMIUM_YES, PremiumShared, premium_dry_run, premium_player,
};
use crate::app::App;
use crate::{
    api::{self, Api, Track},
    audio::{AutomixKey, Input, Opening, Refresh, Source, StreamSpec},
    audio_cache::AudioCache,
    downloads::DownloadError,
    http::FetchError,
    platform::network,
    settings::{AutomixMemory, Quality},
    streams::{self, ResolvedStream, premium},
};

/// Resuming past this skips caching the whole file so podcast resumes don't pull megabytes of already-heard audio.
const CACHE_SKIP_START_SECS: f64 = 30.0;

fn should_keep_stream(has_file: bool, start_at: f64) -> bool {
    !has_file && start_at <= CACHE_SKIP_START_SECS
}

/// Canonical Automix cache key for a YouTube stream or kept copy with a known byte size.
pub(in crate::app) fn automix_key(video_id: &str, stream: &ResolvedStream) -> Option<AutomixKey> {
    (api::is_video_id(video_id) && stream.itag > 0 && stream.size > 0).then(|| AutomixKey {
        key: AutomixMemory::key(video_id, stream.itag),
        bytes: stream.size,
    })
}

/// Music videos never have Premium audio; uploads and High quality do when signed in.
fn wants_premium(
    signed_in: bool,
    video: bool,
    upload: bool,
    quality: Quality,
    forced_free: bool,
) -> bool {
    signed_in && !video && !forced_free && (upload || quality == Quality::High)
}

/// Uploads still get 256 kbps without Premium, while regular songs on free accounts reuse any copy.
fn wants_premium_copy(want_premium: bool, upload: bool, status: u8) -> bool {
    want_premium && (upload || status != PREMIUM_NO)
}

/// The web client's stream for `video_id` through the Premium path's
/// solver, preparing the player first: a Premium one, or with `any_format`
/// the best there is.
async fn solved_stream(
    video_id: &str,
    cookie: &str,
    visitor: &str,
    any_format: bool,
    max_kbps: Option<u64>,
) -> Result<ResolvedStream, FetchError> {
    let player = premium_player().await?;
    match premium::resolve(
        video_id,
        Some(cookie),
        visitor,
        &player,
        any_format,
        max_kbps,
        false,
    )
    .await?
    {
        premium::Outcome::Stream(stream) => Ok(*stream),
        premium::Outcome::NoPremiumFormats => Err("no Premium formats".into()),
    }
}

/// The best stream the web client has, through the Premium path's solver,
/// for when no client hands out plain URLs.
async fn web_fallback(
    video_id: &str,
    cookie: &str,
    visitor: &str,
    max_kbps: Option<u64>,
) -> Result<ResolvedStream, FetchError> {
    let stream = solved_stream(video_id, cookie, visitor, true, max_kbps).await?;
    premium::diag(format!(
        "{video_id}: no client gave a plain URL; playing through the web client"
    ));
    Ok(stream)
}

/// Keeps transient offline errors retryable so SABR rides them out without dropping tokens.
fn reload_error(error: FetchError) -> streams::sabr::SabrError {
    if error.offline {
        streams::sabr::SabrError::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            error.message,
        ))
    } else {
        streams::sabr::SabrError::Refused
    }
}

/// Why a song couldn't be resolved to download, by YouTube's words.
fn download_error(error: FetchError) -> DownloadError {
    if error.offline {
        return DownloadError::Offline;
    }
    let msg = error.message.as_str();
    let lower = msg.to_ascii_lowercase();
    // A bot check asks to sign in too, but it passes with time, not an account.
    if lower.contains("not a bot")
        || lower.contains("403")
        || lower.contains("forbidden")
        || lower.contains("refused")
    {
        return DownloadError::Refused;
    }
    if msg.contains("LOGIN_REQUIRED") || lower.contains("sign in") || lower.contains("signed out") {
        return DownloadError::NeedsSignIn;
    }
    if error.lasting
        || lower.contains("unplayable")
        || lower.contains("unavailable")
        || lower.contains("not playable")
    {
        return DownloadError::Unavailable;
    }
    if lower.contains("no playable audio stream") || lower.contains("no audio") {
        return DownloadError::NoAudio;
    }
    DownloadError::Other(error.message)
}

// The UI remembers the stream for replays, but only the opening needs the
// warmed bytes. Release that extra reference before constructing the source.
fn opening_stream(remembered: &mut ResolvedStream) -> ResolvedStream {
    let stream = remembered.clone();
    remembered.head = Arc::default();
    stream
}

fn source(stream: ResolvedStream, rt: &tokio::runtime::Handle, api: &Api) -> Source {
    let sabr = stream.sabr.map(|details| {
        let user_agent = stream
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("user-agent"))
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        let (itag, size, last_modified, video_id) = (
            stream.itag,
            stream.size,
            details.last_modified,
            details.video_id.clone(),
        );
        let rt_tok = rt.clone();
        let rt_reload = rt.clone();
        let api = api.clone();
        let tokens = streams::sabr::TokenHooks {
            token: Box::new(move |id, cancel| {
                if cancel.is_cancelled() {
                    return None;
                }
                let (id, cancel) = (id.to_owned(), Arc::clone(cancel));
                let task = rt_tok.spawn(async move {
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => None,
                        res = streams::po_token::token(&id) => res.ok().map(|t| t.value),
                    }
                });
                rt_tok.block_on(task).ok().flatten()
            }),
            discard: Box::new(streams::po_token::discard),
        };
        let reload = Box::new(move |cancel: &Arc<streams::sabr::Cancel>| {
            if cancel.is_cancelled() {
                return Err(streams::sabr::SabrError::Cancelled);
            }
            let (api, video_id, cancel) = (api.clone(), video_id.clone(), Arc::clone(cancel));
            let task = rt_reload.spawn(async move {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => Err(streams::sabr::SabrError::Cancelled),
                    res = async {
                        let visitor = api.visitor_data(false).await.map_err(reload_error)?;
                        let fresh =
                            streams::resolve_token(&video_id, &visitor, Some(itag))
                                .await
                                .map_err(reload_error)?;
                        let sabr = fresh.sabr.ok_or(streams::sabr::SabrError::Refused)?;
                        if sabr.last_modified != last_modified || fresh.size != size {
                            return Err(streams::sabr::SabrError::Refused);
                        }
                        Ok((fresh.url, *sabr))
                    } => res,
                }
            });
            rt_reload
                .block_on(task)
                .map_err(|_| streams::sabr::SabrError::Refused)?
        });
        Arc::new(streams::sabr::SabrSession::new(
            stream.url.clone(),
            itag,
            size,
            user_agent,
            *details,
            tokens,
            reload,
        ))
    });
    Source {
        url: stream.url,
        size: stream.size,
        headers: stream.headers,
        head: Arc::unwrap_or_clone(stream.head)
            .into_inner()
            .unwrap_or_default(),
        sabr,
    }
}

/// What a track's stream is resolved with, read from the app's state on the
/// UI thread so the resolving can run, and run again, off it.
struct Resolver {
    api: Api,
    premium: Arc<PremiumShared>,
    video_id: String,
    want_premium: bool,
    /// As asked for as it was made, metered or not.
    quality: Quality,
    /// Opening a song again after its connection dropped, whose failures
    /// say nothing about Premium.
    reopening: bool,
    /// Its play goes to the account's history, as `record_play` decides.
    reports_play: bool,
    /// A song the pointer rests on, which may never play, so its answer says
    /// nothing of the account; a run of hovered uploads would read as no Premium.
    guess: bool,
    /// Music videos never have Premium audio and must never count as Premium misses.
    video: bool,
    /// The account's own upload, which only its signed-in web client plays.
    upload: bool,
}

/// Coalesces identical in-flight `/player` resolves (e.g. clicking Next while
/// `resolve_ahead` is still running) so we never fire duplicate `/player` POSTs.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct InFlightKey {
    video_id: String,
    /// `settings::Quality` has no `Hash` derive, so map its variants to a tag.
    quality: u8,
    want_premium: bool,
    keep_tracking: bool,
    guess: bool,
    video: bool,
    upload: bool,
    account_epoch: u64,
}

fn quality_tag(quality: Quality) -> u8 {
    match quality {
        Quality::Low => 0,
        Quality::Normal => 1,
        Quality::High => 2,
    }
}

type CoalescedOutcome = Result<(ResolvedStream, bool), FetchError>;

#[derive(Default)]
struct ResolveFlights {
    seq: u64,
    active: HashMap<InFlightKey, (u64, watch::Receiver<Option<CoalescedOutcome>>)>,
}

static RESOLVE_FLIGHTS: OnceLock<Mutex<ResolveFlights>> = OnceLock::new();

fn resolve_flights() -> &'static Mutex<ResolveFlights> {
    RESOLVE_FLIGHTS.get_or_init(|| Mutex::new(ResolveFlights::default()))
}

async fn coalesce_resolve<F, Fut>(
    flights: &Mutex<ResolveFlights>,
    key: InFlightKey,
    mut work: F,
) -> CoalescedOutcome
where
    F: FnMut() -> Fut,
    Fut: Future<Output = CoalescedOutcome>,
{
    struct FlightGuard<'a> {
        flights: &'a Mutex<ResolveFlights>,
        key: InFlightKey,
        seq: u64,
    }
    impl Drop for FlightGuard<'_> {
        fn drop(&mut self) {
            let mut map = self.flights.lock().unwrap_or_else(PoisonError::into_inner);
            if map
                .active
                .get(&self.key)
                .is_some_and(|(s, _)| *s == self.seq)
            {
                map.active.remove(&self.key);
            }
        }
    }

    loop {
        let action = {
            let mut map = flights.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((_, rx)) = map.active.get(&key) {
                Err(rx.clone())
            } else {
                map.seq = map.seq.wrapping_add(1);
                let seq = map.seq;
                let (tx, rx) = watch::channel(None);
                map.active.insert(key.clone(), (seq, rx));
                Ok((seq, tx))
            }
        };
        match action {
            Err(mut rx) => loop {
                if let Some(res) = rx.borrow().clone() {
                    return res;
                }
                // Leader was aborted before answering; loop around and take over cleanly.
                if rx.changed().await.is_err() {
                    break;
                }
            },
            Ok((seq, tx)) => {
                let guard = FlightGuard {
                    flights,
                    key: key.clone(),
                    seq,
                };
                let res = work().await;
                drop(guard);
                let _ = tx.send(Some(res.clone()));
                return res;
            }
        }
    }
}

impl Resolver {
    /// Premium when the account has it, else the free stream; with whether the
    /// Premium path settled it, as a copy kept otherwise is asked for again.
    /// A song refused lately fails at once.
    async fn resolve(&self) -> Result<(ResolvedStream, bool), FetchError> {
        if self.reopening {
            return self.resolve_uncached().await;
        }
        let key = InFlightKey {
            video_id: self.video_id.clone(),
            quality: quality_tag(self.quality),
            want_premium: self.want_premium,
            keep_tracking: self.reports_play && !self.guess && self.api.signs_in_as_primary(),
            guess: self.guess,
            video: self.video,
            upload: self.upload,
            account_epoch: self.premium.epoch(),
        };
        coalesce_resolve(resolve_flights(), key, || self.resolve_uncached()).await
    }

    async fn resolve_uncached(&self) -> Result<(ResolvedStream, bool), FetchError> {
        let Self {
            api,
            premium,
            video_id,
            want_premium,
            reopening,
            reports_play,
            guess,
            video,
            ..
        } = self;
        let video_id = video_id.as_str();
        if !api::is_video_id(video_id) {
            return Err("not a YouTube song".into());
        }
        if self.upload {
            // Settled by the Premium path, so a copy kept counts as its.
            return Ok((self.uploaded().await?, true));
        }
        let counts = !guess;
        let refusal_epoch = streams::refusal(video_id)?;
        let account_epoch = premium.epoch();
        let started = Instant::now();
        let visitor = api.visitor_data(false).await?;
        let cookie = api.cookie().filter(|_| *want_premium && !*video);
        let mut settled = false;
        let mut web_refused = false;
        if let Some(cookie) = cookie.as_deref().filter(|_| !premium.skipped()) {
            match premium_player().await {
                Ok(player) => {
                    let known = premium.status() == PREMIUM_YES;
                    match premium::resolve(
                        video_id,
                        Some(cookie),
                        &visitor,
                        &player,
                        known,
                        None,
                        // A reopened song's play was reported already, and a
                        // brand channel's or another login's play must be
                        // reported as it, not as this request asked.
                        *reports_play && counts && !reopening && api.signs_in_as_primary(),
                    )
                    .await
                    {
                        Ok(premium::Outcome::Stream(stream)) => {
                            if stream.premium {
                                premium.clear_soft_misses();
                            }
                            if counts {
                                if stream.premium {
                                    premium.record_hit(account_epoch);
                                    streams::evict_po_tokens();
                                } else if !*video {
                                    premium.record_miss(account_epoch);
                                }
                            }
                            log::info!(
                                "{video_id}: {} stream resolved in {} ms",
                                if stream.premium { "Premium" } else { "web" },
                                started.elapsed().as_millis()
                            );
                            return Ok((*stream, true));
                        }
                        Ok(premium::Outcome::NoPremiumFormats) => {
                            if counts && !*video {
                                premium.record_miss(account_epoch);
                            }
                            settled = true;
                        }
                        // Offline: don't poison Premium or wait on the free clients.
                        Err(e) if e.offline => return Err(e),
                        // The song's fault, not the account's or the player's.
                        Err(e) if e.lasting => {
                            premium::diag(format!("{video_id}: Premium path refused it: {e}"));
                            web_refused = true;
                        }
                        Err(e) => {
                            premium::diag(format!(
                                "{video_id}: Premium path failed, using the free stream: {e}"
                            ));
                            if counts && !reopening {
                                premium.record_error(account_epoch);
                            }
                        }
                    }
                }
                Err(e) if e.offline => return Err(e),
                Err(e) => premium::diag(format!("could not prepare the player: {e}")),
            }
        } else if let Some(cookie) = cookie.filter(|_| counts && !*video)
            && let Some(recheck_epoch) = premium.take_recheck()
        {
            // Checked off the playback path: this song plays the free
            // stream at once, and the next one gets Premium if it is back.
            let premium = Arc::clone(premium);
            let (video_id, visitor) = (video_id.to_owned(), visitor.clone());
            tokio::spawn(async move {
                let Ok(player) = premium_player().await else {
                    return;
                };
                match premium::resolve(
                    &video_id,
                    Some(&cookie),
                    &visitor,
                    &player,
                    false,
                    None,
                    false,
                )
                .await
                {
                    Ok(premium::Outcome::Stream(_)) => {
                        premium.record_hit(recheck_epoch);
                        streams::evict_po_tokens();
                    }
                    Ok(premium::Outcome::NoPremiumFormats) => {
                        premium.mark_rechecked(recheck_epoch);
                    }
                    Err(e) => premium::diag(format!("{video_id}: Premium check failed: {e}")),
                }
            });
        } else if !want_premium
            && !*video
            && premium_dry_run()
            && let Ok(player) = premium_player().await
        {
            // Times the Premium path without an account; the result is
            // discarded as YouTube won't serve it anonymously.
            let dry = Instant::now();
            let result =
                premium::resolve(video_id, None, &visitor, &player, false, None, false).await;
            premium::diag(format!(
                "{video_id}: dry run {} in {} ms",
                if result.is_ok() { "resolved" } else { "failed" },
                dry.elapsed().as_millis()
            ));
        }
        let result = self.free(&visitor, None, !web_refused).await;
        if let Err(e) = &result
            && e.lasting
        {
            streams::refuse(video_id, &e.message, refusal_epoch);
        }
        Ok((result?, settled))
    }

    /// The stream to download. Uses session-only soft misses so batch downloads
    /// never flip persistent `no_premium` whilst still skipping repeated double-resolves.
    async fn for_keeping(&self) -> Result<ResolvedStream, DownloadError> {
        let video_id = self.video_id.as_str();
        if !api::is_video_id(video_id) {
            return Err(DownloadError::Unavailable);
        }
        if self.upload {
            return self.uploaded().await.map_err(download_error);
        }
        let epoch = self.premium.epoch();
        let visitor = self.api.visitor_data(false).await.map_err(download_error)?;
        let cookie = self.api.cookie().filter(|_| {
            self.want_premium
                && !self.video
                && !self.premium.skipped()
                && !self.premium.soft_skipped()
        });
        if let Some(cookie) = cookie {
            match premium_player().await {
                Ok(player) => {
                    let any_format = self.premium.status() == PREMIUM_YES;
                    match premium::resolve(
                        video_id,
                        Some(&cookie),
                        &visitor,
                        &player,
                        any_format,
                        None,
                        false,
                    )
                    .await
                    {
                        Ok(premium::Outcome::Stream(stream)) => {
                            if stream.premium {
                                self.premium.clear_soft_misses();
                            } else if !self.video {
                                self.premium.record_soft_miss(epoch);
                            }
                            return Ok(*stream);
                        }
                        Ok(premium::Outcome::NoPremiumFormats) => {
                            if !self.video {
                                self.premium.record_soft_miss(epoch);
                            }
                        }
                        Err(e) if e.offline => return Err(DownloadError::Offline),
                        Err(_) => {}
                    }
                }
                Err(e) if e.offline => return Err(DownloadError::Offline),
                Err(_) => {}
            }
        }
        self.free(&visitor, None, true)
            .await
            .map_err(download_error)
    }

    /// A fresh URL for the same file. A free stream, web-client ones too, is
    /// asked of the plain-URL clients in format `itag`, so one googlevideo
    /// refuses still plays. Counts nothing towards the Premium counters, as
    /// the song already counted, but has the player checked sooner.
    async fn refresh(&self, was_premium: bool, itag: u32) -> Result<ResolvedStream, String> {
        let video_id = self.video_id.as_str();
        premium::diag(format!(
            "{video_id}: stream refused partway; asking for a fresh URL"
        ));
        if self.upload {
            // Its URLs are solved by the Premium path's player too.
            self.premium.suspect_player();
            return self.uploaded().await.map_err(Into::into);
        }
        let visitor = self.api.visitor_data(false).await?;
        if !was_premium {
            return self
                .free(&visitor, Some(itag), true)
                .await
                .map_err(Into::into);
        }
        self.premium.suspect_player();
        let cookie = self.api.cookie().ok_or("signed out")?;
        solved_stream(video_id, &cookie, &visitor, false, None)
            .await
            .map_err(Into::into)
    }

    /// An upload's best stream at the quality asked, from the signed-in web
    /// client, as no other plays it; counted nowhere, as it says nothing
    /// about Premium or the song.
    async fn uploaded(&self) -> Result<ResolvedStream, FetchError> {
        let cookie = self.api.cookie().ok_or("Sign in to play your uploads")?;
        let visitor = self.api.visitor_data(false).await?;
        let (id, max_kbps) = (self.video_id.as_str(), self.quality.max_kbps());
        let stream = solved_stream(id, &cookie, &visitor, true, max_kbps).await?;
        Ok(ResolvedStream {
            premium: false,
            ..stream
        })
    }

    /// The first plain-URL client to answer (at `itag`, if given), then,
    /// signed in and with `ask_web`, the web client.
    async fn free(
        &self,
        visitor: &str,
        itag: Option<u32>,
        ask_web: bool,
    ) -> Result<ResolvedStream, FetchError> {
        let Self {
            api,
            video_id,
            quality,
            ..
        } = self;
        let (video_id, max_kbps) = (video_id.as_str(), quality.max_kbps());
        let free = Instant::now();
        let initial = if self.guess {
            streams::resolve_speculative(video_id, visitor, max_kbps, itag).await
        } else {
            streams::resolve(video_id, visitor, max_kbps, itag).await
        };
        let result = match initial {
            Ok(stream) => Ok(stream),
            // A fresh visitor ID helps neither offline nor a song refused for good.
            Err(e) if e.offline || e.lasting => Err(e),
            // YouTube sometimes bot-checks a visitor ID; retry with a fresh one.
            Err(e) => {
                log::debug!("retrying with a new visitor ID: {}", e.message);
                let fresh = api.visitor_data(true).await?;
                let result = if self.guess {
                    streams::resolve_speculative(video_id, &fresh, max_kbps, itag).await
                } else {
                    streams::resolve(video_id, &fresh, max_kbps, itag).await
                };
                // Only a fresh ID working shows the old one was at fault;
                // both failing points at the song instead.
                if result.is_ok() {
                    api.forget_visitor(visitor);
                }
                result
            }
        };
        log::info!(
            "{video_id}: free stream resolved in {} ms",
            free.elapsed().as_millis()
        );
        match result {
            Ok(stream) => Ok(stream),
            Err(e) if e.offline => Err(e),
            // Signed in, the web client's scrambled URLs are a last resort,
            // read by the Premium solver whether or not the account has Premium.
            Err(e) => match api.cookie().filter(|_| ask_web) {
                Some(cookie) => web_fallback(video_id, &cookie, visitor, max_kbps)
                    .await
                    .map_err(|web| {
                        log::debug!("{video_id}: web client fallback failed: {web}");
                        FetchError {
                            lasting: e.lasting && web.lasting,
                            ..e
                        }
                    }),
                None => Err(e),
            },
        }
    }
}

/// Whether a stream resolved ahead was asked for at `quality`, which a
/// connection gone metered, or back, may have changed since.
fn asked_at(stream: &ResolvedStream, quality: Quality) -> bool {
    stream.asked.is_none_or(|(asked, _)| asked == quality)
}

// stash the serving client returned on a mid-stream URL refresh for stats for nerds
fn record_refreshed_client(
    clients: &Mutex<HashMap<u64, Option<&'static str>>>,
    item_id: u64,
    client: Option<&'static str>,
) {
    if item_id == 0 {
        return;
    }
    clients
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(item_id, client);
}

impl App {
    fn resolver_parts(
        &self,
        video_id: String,
        video: bool,
        upload: bool,
        quality: Quality,
    ) -> Resolver {
        let state = self.state.borrow();
        let forced_free = state.playback.force_free.as_deref() == Some(video_id.as_str());
        let want_premium = wants_premium(state.signed_in, video, upload, quality, forced_free);
        Resolver {
            api: self.api.clone(),
            premium: Arc::clone(&self.premium),
            reopening: state.playback.reopening(&video_id),
            reports_play: state.reports_plays(),
            video,
            upload,
            video_id,
            want_premium,
            quality,
            guess: false,
        }
    }

    fn resolver_for(&self, track: &Track, quality: Quality) -> Resolver {
        self.resolver_parts(track.id.clone(), track.video, track.upload, quality)
    }

    fn resolver_for_id(&self, video_id: String, quality: Quality) -> Resolver {
        let (video, upload) = {
            let state = self.state.borrow();
            state
                .queue
                .items()
                .chain(&state.download_queue)
                .find(|t| t.id == video_id)
                .map_or((false, false), |t| (t.video, t.upload))
        };
        self.resolver_parts(video_id, video, upload, quality)
    }

    /// The playing song's stream and when it was resolved, while the player
    /// holds all of it, so a replay plays from memory (its URL may have expired).
    pub(in crate::app) fn held_stream(&self, video_id: &str) -> Option<(ResolvedStream, Instant)> {
        let state = self.state.borrow();
        let (id, stream, at) = state.playback.playing.as_ref()?;
        (id == video_id && self.player.holds(&stream.url)).then(|| (stream.clone(), *at))
    }

    /// The user's own FLAC of the song, a download or local file first, then
    /// a stream held whole or kept, as any other prefetched (for Previous,
    /// say) would download again. A `guess` is a song the pointer rests on
    /// (`Resolver::guess`).
    pub(in crate::app) fn resolve_future(
        self: &Rc<Self>,
        track: &Track,
        prefetched: Option<ResolvedStream>,
        guess: bool,
    ) -> impl Future<Output = Result<ResolvedStream, String>> + Send + use<> {
        let own = self.own_flac(&track.id);
        // Only `own_flac`, `offline_stream` and `find` vouch for a file, which
        // may since have gone.
        let offline = self.offline_stream(&track.id);
        let prefetched = prefetched.filter(|s| s.file.is_none());
        let held = prefetched
            .as_ref()
            .is_some_and(|s| self.player.holds(&s.url));
        let quality = self.state.borrow().settings.quality_now(network::metered);
        let resolver = Resolver {
            guess,
            ..self.resolver_for(track, quality)
        };
        let want_premium = resolver.want_premium;
        let premium_copy = wants_premium_copy(want_premium, resolver.upload, self.premium.status());
        async move {
            if let Some(own) = own
                && let Some(stream) = own.await
            {
                return Ok(stream);
            }
            if let Some(stream) = offline {
                return Ok(stream);
            }
            let prefetched = match prefetched {
                Some(stream) if held => return Ok(stream),
                prefetched => prefetched.filter(|s| asked_at(s, quality)),
            };
            let cache = AudioCache::default();
            if cache.may_hold(&resolver.video_id) {
                let id = resolver.video_id.clone();
                // Off Tokio's workers, as a sleeping disk can take a while.
                let kept =
                    tokio::task::spawn_blocking(move || cache.find(&id, quality, premium_copy));
                if let Ok(Some(stream)) = kept.await {
                    return Ok(stream);
                }
            }
            match prefetched {
                Some(stream) => Ok(stream),
                None => match resolver.resolve().await {
                    Ok((stream, settled)) => Ok(ResolvedStream {
                        asked: (!stream.is_lesser()).then_some((quality, want_premium && settled)),
                        ..stream
                    }),
                    // Offline, any whole cached copy plays rather than failing.
                    Err(e) if e.offline => {
                        let cache = AudioCache::default();
                        if !cache.may_hold(&resolver.video_id) {
                            return Err(e.into());
                        }
                        let id = resolver.video_id;
                        let any = tokio::task::spawn_blocking(move || cache.find_any(&id));
                        match any.await {
                            Ok(Some(stream)) => Ok(stream),
                            _ => Err(e.into()),
                        }
                    }
                    Err(e) => Err(e.into()),
                },
            }
        }
    }

    /// `track`'s stream to download, from YouTube, at the quality set
    /// whether metered or not, as it is kept for good.
    pub(in crate::app) fn keeping_future(
        &self,
        track: &Track,
    ) -> impl Future<Output = Result<ResolvedStream, DownloadError>> + Send + use<> {
        let resolver = self.resolver_for(track, self.state.borrow().settings.quality);
        async move { resolver.for_keeping().await }
    }

    /// A fresh remote stream for Cast, never a local file, a copy kept or Premium.
    pub(super) fn cast_resolve_future(
        &self,
        track: &Track,
    ) -> impl Future<Output = Result<ResolvedStream, FetchError>> + Send + use<> {
        let quality = self.state.borrow().settings.quality_now(network::metered);
        // It plays on another device, so it isn't this PC's play to report.
        let resolver = Resolver {
            want_premium: false,
            reports_play: false,
            reopening: false,
            ..self.resolver_for(track, quality)
        };
        async move { resolver.resolve().await.map(|(stream, _)| stream) }
    }

    /// The player's spec for `video_id`'s stream.
    pub(in crate::app) fn stream_spec(
        &self,
        video_id: &str,
        remembered: &mut ResolvedStream,
        start_at: f64,
        item_id: u64,
    ) -> StreamSpec {
        let mut stream = opening_stream(remembered);
        let file = stream.file.take();
        // Before the opening takes the mime, which the copy kept is filed with.
        let keep = should_keep_stream(file.is_some(), start_at)
            .then(|| AudioCache::default().keep(video_id, &stream))
            .flatten();
        let opening = Opening {
            item_id,
            from_copy: false,
            mime: std::mem::take(&mut stream.mime),
            loudness_db: stream.levelled_loudness_db(),
            start_at,
        };
        let input = match file {
            Some(path) => Input::File(path),
            None => {
                let (source, refresh) = self.remote_source_for(video_id, stream, item_id);
                Input::Stream(source, refresh, keep)
            }
        };
        StreamSpec { input, opening }
    }

    /// Where `video_id`'s stream downloads from. A URL refused partway is
    /// asked for again, then from another client if that is refused too.
    pub(in crate::app) fn remote_source(
        &self,
        video_id: &str,
        stream: ResolvedStream,
    ) -> (Source, Refresh) {
        self.remote_source_for(video_id, stream, 0)
    }

    /// `remote_source` for a playing item, whose refreshed client stats show.
    fn remote_source_for(
        &self,
        video_id: &str,
        stream: ResolvedStream,
        item_id: u64,
    ) -> (Source, Refresh) {
        // As it was asked for; a download's is the quality set.
        let quality = (stream.asked).map_or(self.state.borrow().settings.quality, |(q, _)| q);
        let resolver = Arc::new(self.resolver_for_id(video_id.to_owned(), quality));
        let refreshed_clients =
            (item_id != 0).then(|| Arc::clone(&self.state.borrow().playback.refreshed_clients));
        let (rt, api, was_premium, itag, client_name) = (
            self.rt.clone(),
            self.api.clone(),
            stream.premium,
            stream.itag,
            stream.client,
        );
        let initial = source(stream, &rt, &api);
        let mut client = client_name;
        let refresh = Box::new(move |again: bool| {
            let (resolver, rt_bg, api_bg) = (Arc::clone(&resolver), rt.clone(), api.clone());
            let cut = again.then_some(client).flatten();
            // Spawned rather than driven here: a runtime shutting down on
            // exit drops the task and the wait errors, where this would panic.
            let task = rt.spawn(async move {
                if let Some(name) = cut {
                    streams::cut_off(name);
                }
                resolver.refresh(was_premium, itag).await
            });
            let stream = rt
                .block_on(task)
                .map_err(|_| "the refresh did not finish".to_owned())??;
            client = stream.client;
            if let Some(refreshed) = &refreshed_clients {
                record_refreshed_client(refreshed, item_id, stream.serving_client());
            }
            Ok(source(stream, &rt_bg, &api_bg))
        });
        (initial, refresh)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn handoff_moves_a_warmed_head_unless_another_consumer_needs_it() {
        let api = signed_out_resolver("test", false).api;
        let rt = tokio::runtime::Handle::current();
        for shared in [false, true] {
            let mut stream = ResolvedStream {
                size: 1_000_000,
                ..Default::default()
            };
            let bytes = vec![9; streams::HEAD_LEN];
            let ptr = bytes.as_ptr();
            stream.head.set(bytes).unwrap();
            let other = shared.then(|| stream.clone());
            let opened = source(opening_stream(&mut stream), &rt, &api);
            assert!(stream.head.get().is_none());
            assert_eq!(opened.head.len(), streams::HEAD_LEN);
            if let Some(other) = other {
                assert_eq!(other.head.get().unwrap(), &opened.head);
            } else {
                assert_eq!(ptr, opened.head.as_ptr());
            }
        }
    }

    #[test]
    fn a_stream_resolved_ahead_must_match_the_quality_now() {
        let at = |asked| ResolvedStream {
            asked,
            ..Default::default()
        };
        assert!(asked_at(&at(Some((Quality::Low, false))), Quality::Low));
        assert!(!asked_at(&at(Some((Quality::High, true))), Quality::Low));
        assert!(!asked_at(&at(Some((Quality::Low, false))), Quality::High));
        assert!(asked_at(&at(None), Quality::Low), "not asked for here");
    }

    #[test]
    fn skips_premium_for_videos_and_treats_uploads_as_premium_copy() {
        assert!(!wants_premium(true, true, false, Quality::High, false));
        assert!(wants_premium(true, false, false, Quality::High, false));
        assert!(!wants_premium(true, false, false, Quality::Normal, false));
        assert!(wants_premium(true, false, true, Quality::Normal, false));
        assert!(!wants_premium(false, false, false, Quality::High, false));
        assert!(!wants_premium(true, false, false, Quality::High, true));

        // Free accounts reuse any copy for songs, whilst uploads keep their 256 kbps copy.
        assert!(!wants_premium_copy(true, false, PREMIUM_NO));
        assert!(wants_premium_copy(true, true, PREMIUM_NO));
        assert!(wants_premium_copy(true, false, PREMIUM_YES));
    }

    #[test]
    fn sabr_reload_keeps_offline_errors_as_connection_drops() {
        let offline = reload_error(FetchError {
            message: "timed out".into(),
            offline: true,
            lasting: false,
        });
        assert!(offline.is_connection());
        assert!(!offline.is_refused());

        let refused = reload_error(FetchError::from("no playable audio stream"));
        assert!(refused.is_refused());
        assert!(!refused.is_connection());
    }

    #[test]
    fn record_refreshed_client_skips_zero_and_preserves_explicit_none() {
        let map = Mutex::new(HashMap::new());
        record_refreshed_client(&map, 0, Some("VISIONOS"));
        assert!(map.lock().unwrap().is_empty());

        record_refreshed_client(&map, 7, Some("WEB_REMIX"));
        assert_eq!(map.lock().unwrap().get(&7), Some(&Some("WEB_REMIX")));

        record_refreshed_client(&map, 7, None);
        assert_eq!(map.lock().unwrap().get(&7), Some(&None));
    }

    // signed out, with no cache folder, so nothing reaches the network or disk
    fn signed_out_resolver(id: &str, upload: bool) -> Resolver {
        let dir = std::env::temp_dir().join("lily-resolve-unit-nonexistent");
        Resolver {
            api: Api::in_dir(&dir, None),
            premium: Arc::new(PremiumShared::new(false, false)),
            video_id: id.to_owned(),
            want_premium: false,
            quality: Quality::High,
            reopening: false,
            reports_play: false,
            guess: false,
            video: false,
            upload,
        }
    }

    #[test]
    fn resolver_rejects_local_tracks_and_signed_out_uploads_without_network() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let local_res = signed_out_resolver("local:C:\\music\\song.flac", false);
        let err = rt.block_on(local_res.resolve()).unwrap_err();
        assert_eq!(err.message, "not a YouTube song");
        assert!(!err.offline);

        let upload_res = signed_out_resolver("dQw4w9WgXcQ", true);
        let err = rt.block_on(upload_res.resolve()).unwrap_err();
        assert_eq!(err.message, "Sign in to play your uploads");
        assert!(!err.offline);
    }

    #[test]
    fn maps_fetch_errors_to_typed_download_errors() {
        let err = |message: &str, offline, lasting| FetchError {
            message: message.into(),
            offline,
            lasting,
        };
        assert_eq!(
            download_error(err("Sign in failed offline", true, true)),
            DownloadError::Offline
        );
        assert_eq!(
            download_error(err("not playable (LOGIN_REQUIRED)", false, false)),
            DownloadError::NeedsSignIn
        );
        assert_eq!(
            download_error(err("Sign in to play your uploads", false, false)),
            DownloadError::NeedsSignIn
        );
        assert_eq!(
            download_error(err("Sign in to confirm your age", false, true)),
            DownloadError::NeedsSignIn
        );
        assert_eq!(
            download_error(err("Sign in to confirm you're not a bot", false, false)),
            DownloadError::Refused
        );
        assert_eq!(
            download_error(err("This video is private", false, true)),
            DownloadError::Unavailable
        );
        assert_eq!(
            download_error(err("Video unavailable", false, false)),
            DownloadError::Unavailable
        );
        assert_eq!(
            download_error(err("track is unplayable in this region", false, false)),
            DownloadError::Unavailable
        );
        assert_eq!(
            download_error(err(
                "HTTP status client error (403 Forbidden)",
                false,
                false
            )),
            DownloadError::Refused
        );
        assert_eq!(
            download_error(err("stream refused by YouTube", false, false)),
            DownloadError::Refused
        );
        assert_eq!(
            download_error(err("no playable audio stream", false, false)),
            DownloadError::NoAudio
        );
        assert_eq!(
            download_error(err("unexpected player response: eof", false, false)),
            DownloadError::Other("unexpected player response: eof".into())
        );
    }

    #[test]
    fn keeping_resolver_returns_typed_errors_and_send_static_future() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let local_res = signed_out_resolver("local:C:\\music\\song.flac", false);
        assert_eq!(
            rt.block_on(local_res.for_keeping()).unwrap_err(),
            DownloadError::Unavailable
        );

        let upload_res = signed_out_resolver("dQw4w9WgXcQ", true);
        assert_eq!(
            rt.block_on(upload_res.for_keeping()).unwrap_err(),
            DownloadError::NeedsSignIn
        );

        fn require_send_static<
            F: Future<Output = Result<ResolvedStream, DownloadError>> + Send + 'static,
        >(
            _: F,
        ) {
        }
        let _signature_check: fn(&App) = |app| {
            let fut = {
                let track = Track::default();
                app.keeping_future(&track)
            };
            require_send_static(fut);
        };
    }

    #[test]
    fn skips_audio_cache_keep_on_late_resume() {
        assert!(should_keep_stream(false, 0.0));
        assert!(should_keep_stream(false, 30.0));
        assert!(!should_keep_stream(false, 30.1));
        assert!(!should_keep_stream(false, 1200.0));
        assert!(!should_keep_stream(true, 0.0));
    }

    #[test]
    fn coalesces_concurrent_identical_resolves_and_recovers_on_leader_abort() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            let flights = Arc::new(Mutex::new(ResolveFlights::default()));
            let calls = Arc::new(AtomicUsize::new(0));
            let gate = Arc::new(tokio::sync::Notify::new());
            let started = Arc::new(tokio::sync::Notify::new());
            let key = InFlightKey {
                video_id: "dQw4w9WgXcQ".into(),
                quality: quality_tag(Quality::High),
                want_premium: false,
                keep_tracking: false,
                guess: false,
                video: false,
                upload: false,
                account_epoch: 0,
            };

            let (f1, c1, g1, s1, k1) = (
                Arc::clone(&flights),
                Arc::clone(&calls),
                Arc::clone(&gate),
                Arc::clone(&started),
                key.clone(),
            );
            let t1 = tokio::spawn(async move {
                coalesce_resolve(&f1, k1, || {
                    let (c, g, s) = (Arc::clone(&c1), Arc::clone(&g1), Arc::clone(&s1));
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        s.notify_one();
                        g.notified().await;
                        Ok((
                            ResolvedStream {
                                url: "https://rr1.googlevideo.com/v?itag=251".into(),
                                itag: 251,
                                ..Default::default()
                            },
                            false,
                        ))
                    }
                })
                .await
            });
            started.notified().await;

            let (f2, c2, k2) = (Arc::clone(&flights), Arc::clone(&calls), key.clone());
            let t2 = tokio::spawn(async move {
                coalesce_resolve(&f2, k2, || {
                    let c = Arc::clone(&c2);
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        Err(FetchError::from("follower should not execute"))
                    }
                })
                .await
            });
            // Single-threaded runtime runs `t2` right into its watch wait before returning here.
            tokio::task::yield_now().await;
            gate.notify_one();

            let (r1, r2) = tokio::join!(t1, t2);
            assert_eq!(r1.unwrap().unwrap().0.itag, 251);
            assert_eq!(r2.unwrap().unwrap().0.itag, 251);
            assert_eq!(
                calls.load(Ordering::SeqCst),
                1,
                "concurrent resolves share one /player request"
            );

            // Aborting the leader lets a waiting follower take over cleanly.
            let started2 = Arc::new(tokio::sync::Notify::new());
            let (f3, s3, k3) = (Arc::clone(&flights), Arc::clone(&started2), key.clone());
            let leader = tokio::spawn(async move {
                coalesce_resolve(&f3, k3, || {
                    let s = Arc::clone(&s3);
                    async move {
                        s.notify_one();
                        std::future::pending::<CoalescedOutcome>().await
                    }
                })
                .await
            });
            started2.notified().await;

            let (f4, k4) = (Arc::clone(&flights), key);
            let follower = tokio::spawn(async move {
                coalesce_resolve(&f4, k4, || async {
                    Ok((
                        ResolvedStream {
                            itag: 140,
                            ..Default::default()
                        },
                        true,
                    ))
                })
                .await
            });
            tokio::task::yield_now().await;
            leader.abort();
            let (stream, settled) = follower.await.unwrap().unwrap();
            assert_eq!(stream.itag, 140);
            assert!(settled);
        });
    }
}
