//! Listening history import into Replay from Spotify JSON exports, Google
//! Takeout `watch-history.json` or a public Last.fm account.

use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use slint::{ComponentHandle, ModelRc, SharedString};
use tokio::task::{AbortHandle, JoinSet};

use crate::{
    HistoryImport,
    api::{
        self, Route, Track,
        listening_history::{HistorySource, ListeningHistory, SongKey},
    },
    app::{App, library::import::SearchRun, local_now},
    i18n::{tr, trn},
    lastfm,
    platform::file_dialog::Pick,
    scrobbling::Error as ScrobbleError,
    settings::{Replay, local_offset_at},
};

/// Top unmatched songs searched on YouTube Music; the rest still add their time.
const MAX_SEARCHED: usize = 300;
/// Safety cap on Last.fm pagination (500 * 200 = 100k scrobbles).
const MAX_LASTFM_PAGES: u32 = 500;
const LASTFM_PAGE_LIMIT: u32 = 200;
/// Bounded width and pacing keep parallel pagination safely under Last.fm's 5 req/s limit.
const MAX_PAGE_CONCURRENCY: usize = 3;
const MAX_PENDING_LOOKAHEAD: usize = 12;
const MIN_PAGE_INTERVAL: Duration = Duration::from_millis(220);
const MAX_RATE_LIMIT_BACKOFF: Duration = Duration::from_secs(30);
const PAGE_ATTEMPTS: u32 = 3;

/// Shares request spacing and 429 cooldowns across all Last.fm page workers and retries.
struct Pacer {
    interval: Duration,
    next_slot: Mutex<Instant>,
}

impl Pacer {
    fn new(interval: Duration) -> Self {
        Self {
            interval,
            next_slot: Mutex::new(Instant::now()),
        }
    }

    async fn wait_turn(&self) {
        loop {
            let wait_until = {
                let mut slot = self
                    .next_slot
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let now = Instant::now();
                if now < *slot {
                    Some(*slot)
                } else {
                    *slot = now + self.interval;
                    None
                }
            };
            let Some(until) = wait_until else {
                return;
            };
            tokio::time::sleep_until(tokio::time::Instant::from_std(until)).await;
        }
    }

    fn backoff(&self, wait: Duration) {
        let clamped = wait.min(MAX_RATE_LIMIT_BACKOFF);
        let until = Instant::now() + clamped;
        let mut slot = self
            .next_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if until > *slot {
            *slot = until;
        }
    }
}

async fn fetch_page_with_retry<F, Fut>(
    page: u32,
    pacer: &Pacer,
    fetch_page: &F,
) -> Result<lastfm::RecentPage, ScrobbleError>
where
    F: Fn(u32) -> Fut,
    Fut: Future<Output = Result<lastfm::RecentPage, ScrobbleError>>,
{
    let mut attempt = 1u32;
    loop {
        match fetch_page(page).await {
            Ok(resp) => return Ok(resp),
            Err(ScrobbleError::RateLimited(wait)) if attempt < PAGE_ATTEMPTS => {
                pacer.backoff(wait);
                attempt += 1;
                pacer.wait_turn().await;
            }
            Err(ScrobbleError::Failed(_)) if attempt < PAGE_ATTEMPTS => {
                tokio::time::sleep(Duration::from_secs(2 * u64::from(attempt))).await;
                attempt += 1;
                pacer.wait_turn().await;
            }
            Err(err) => return Err(err),
        }
    }
}

/// Reads Last.fm pages with bounded 3-worker pacing, appending pages in exact order via `BTreeMap`.
async fn fetch_lastfm_pages<F, Fut, P>(
    page_interval: Duration,
    fetch_page: Arc<F>,
    on_progress: P,
) -> api::Result<ListeningHistory>
where
    F: Fn(u32) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<lastfm::RecentPage, ScrobbleError>> + Send + 'static,
    P: Fn(u32, u32),
{
    let mut history = ListeningHistory::with_source(HistorySource::LastFm);
    let pacer = Arc::new(Pacer::new(page_interval));
    let first = fetch_page_with_retry(1, &pacer, fetch_page.as_ref())
        .await
        .map_err(|e| e.to_string())?;
    history.append_lastfm(&first.tracks);
    let total = first.total_pages.min(MAX_LASTFM_PAGES);
    if total > 1 {
        on_progress(1, total);
    }
    if first.tracks.is_empty() || total <= 1 {
        return Ok(history);
    }
    if !page_interval.is_zero() {
        pacer.backoff(page_interval);
    }

    let mut next_to_launch = 2u32;
    let mut next_to_append = 2u32;
    let mut in_flight = 0usize;
    let mut completed = 1u32;
    let mut pending: BTreeMap<u32, Vec<lastfm::RecentTrack>> = BTreeMap::new();
    let mut tasks = JoinSet::new();

    loop {
        while next_to_launch <= total
            && in_flight < MAX_PAGE_CONCURRENCY
            && (next_to_launch - next_to_append) < MAX_PENDING_LOOKAHEAD as u32
        {
            pacer.wait_turn().await;
            let page_num = next_to_launch;
            next_to_launch += 1;
            in_flight += 1;
            let pacer = Arc::clone(&pacer);
            let fetch_page = Arc::clone(&fetch_page);
            tasks.spawn(async move {
                let resp = fetch_page_with_retry(page_num, &pacer, fetch_page.as_ref()).await?;
                Ok::<(u32, Vec<lastfm::RecentTrack>), ScrobbleError>((page_num, resp.tracks))
            });
        }
        let Some(joined) = tasks.join_next().await else {
            break;
        };
        in_flight -= 1;
        let (page_num, tracks) = match joined {
            Ok(Ok(item)) => item,
            Ok(Err(err)) => {
                tasks.abort_all();
                return Err(err.to_string());
            }
            Err(err) => {
                tasks.abort_all();
                return Err(err.to_string());
            }
        };
        completed += 1;
        on_progress(completed, total);
        pending.insert(page_num, tracks);
        while let Some(ready) = pending.remove(&next_to_append) {
            history.append_lastfm(&ready);
            next_to_append += 1;
        }
    }
    Ok(history)
}

/// Active history import dialog state held on `App`.
pub(in crate::app) struct HistoryImportState {
    generation: Arc<AtomicU64>,
    reading: Option<AbortHandle>,
    run: Option<Run>,
}

impl Default for HistoryImportState {
    fn default() -> Self {
        Self {
            generation: Arc::new(AtomicU64::new(0)),
            reading: None,
            run: None,
        }
    }
}

impl HistoryImportState {
    fn reset(&mut self) -> u64 {
        let next = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        if let Some(task) = self.reading.take() {
            task.abort();
        }
        self.run = None;
        next
    }
}

impl Drop for HistoryImportState {
    fn drop(&mut self) {
        if let Some(task) = self.reading.take() {
            task.abort();
        }
    }
}

struct Run {
    history: ListeningHistory,
    search: SearchRun,
}

impl Run {
    fn new(history: ListeningHistory) -> Self {
        let limit = history.searched().min(MAX_SEARCHED);
        Self {
            search: SearchRun::new(history.songs()[..limit].to_vec()),
            history,
        }
    }

    fn matched_map(&self) -> HashMap<SongKey, Track> {
        (self.search.matches())
            .map(|(row, track)| (SongKey::from_row(row), track.clone()))
            .collect()
    }

    fn status(&self) -> String {
        self.search.status(Vec::new(), || {
            trn!(
                "{n} play ready to add",
                "{n} plays ready to add",
                self.history.plays().len() as u64
            )
        })
    }
}

/// Reads Spotify or Google Takeout JSON files sequentially so each drops before the next.
fn read_history_files(
    paths: Vec<PathBuf>,
    cancelled: impl Fn() -> bool,
) -> api::Result<Option<ListeningHistory>> {
    let mut history = ListeningHistory::new();
    for path in paths {
        if cancelled() {
            return Ok(None);
        }
        history.read_file(&path)?;
    }
    if cancelled() {
        return Ok(None);
    }
    if history.is_empty() {
        return Err(tr!("Found no listening history in those files").to_owned());
    }
    Ok(Some(history))
}

impl App {
    /// Opens the listening history import dialog on the source chooser.
    pub(in crate::app) fn open_history_import(&self) {
        self.history_import.borrow_mut().reset();
        let ui = self.ui();
        let lastfm_user = ui.get_lastfm_user();
        let global = ui.global::<HistoryImport>();
        global.set_lastfm_available(lastfm::available());
        global.set_lastfm_user(lastfm_user);
        global.set_phase(0);
        global.set_status(SharedString::new());
        global.set_note(SharedString::new());
        global.set_progress(0.0);
        global.set_items(ModelRc::default());
        global.set_done(false);
        global.set_can_retry(false);
        global.set_saving(false);
        global.set_open(true);
    }

    /// Returns from an empty/error state back to choosing a source.
    pub(in crate::app) fn reset_history_import(&self) {
        self.history_import.borrow_mut().reset();
        let ui = self.ui();
        let global = ui.global::<HistoryImport>();
        global.set_phase(0);
        global.set_status(SharedString::new());
        global.set_note(SharedString::new());
        global.set_items(ModelRc::default());
        global.set_done(false);
        global.set_can_retry(false);
        global.set_saving(false);
    }

    /// Opens the multi-file JSON picker for Spotify or Google Takeout exports.
    pub(in crate::app) fn pick_history_files(self: &Rc<Self>) {
        let generation = self
            .history_import
            .borrow()
            .generation
            .load(Ordering::Acquire);
        self.pick_many(
            Pick::JsonFiles,
            std::convert::identity,
            move |app, paths| {
                if app
                    .history_import
                    .borrow()
                    .generation
                    .load(Ordering::Acquire)
                    != generation
                {
                    return;
                }
                app.prepare_history_import(paths);
            },
        );
    }

    /// Reads recent scrobbles for a public Last.fm username within Replay's window.
    pub(in crate::app) fn fetch_lastfm_history(self: &Rc<Self>, username: &str) {
        let username = username.trim().to_owned();
        if username.is_empty() {
            return self.toast(tr!("Enter a Last.fm username"));
        }
        Replay::hand_over(std::mem::take(&mut self.state.borrow_mut().replay));
        let (generation, counter) = {
            let mut state = self.history_import.borrow_mut();
            let generation = state.reset();
            (generation, Arc::clone(&state.generation))
        };
        let ui = self.ui();
        let global = ui.global::<HistoryImport>();
        global.set_phase(1);
        global.set_status(tr!("Reading from Last.fm…").into());

        let now = local_now();
        let weak_ui = self.ui.clone();
        let task = self.spawn(
            async move {
                let replay = tokio::task::spawn_blocking(Replay::load)
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(|e| e.to_string())?;
                let Some((from, to)) = replay.scrobble_window(now) else {
                    return api::Result::Ok(None);
                };
                let user = Arc::new(username);
                let fetch_page = Arc::new(move |page: u32| {
                    let user = Arc::clone(&user);
                    async move {
                        lastfm::recent_tracks_in(
                            &user,
                            Some(from),
                            Some(to),
                            page,
                            LASTFM_PAGE_LIMIT,
                        )
                        .await
                    }
                });
                let history = fetch_lastfm_pages(MIN_PAGE_INTERVAL, fetch_page, |done, total| {
                    let c = Arc::clone(&counter);
                    let msg = tr!("Read {} of {} pages from Last.fm", done, total);
                    let _ = weak_ui.upgrade_in_event_loop(move |ui| {
                        if c.load(Ordering::Acquire) == generation {
                            ui.global::<HistoryImport>().set_status(msg.into());
                        }
                    });
                })
                .await?;
                let ranked = tokio::task::spawn_blocking(move || {
                    replay.importable(&history, local_offset_at)
                })
                .await
                .map_err(|e| e.to_string())?;
                Ok((!ranked.is_empty()).then_some(ranked))
            },
            move |app, result| {
                let mut state = app.history_import.borrow_mut();
                if state.generation.load(Ordering::Acquire) != generation {
                    return;
                }
                state.reading = None;
                drop(state);
                match result {
                    Ok(Some(ranked)) => app.start_history_matching(ranked),
                    Ok(None) => app.show_history_empty(),
                    Err(e) => app.show_history_message(&tr!("Couldn't read Last.fm: {}", e)),
                }
            },
        );
        self.history_import.borrow_mut().reading = Some(task);
    }

    fn prepare_history_import(self: &Rc<Self>, paths: Vec<PathBuf>) {
        Replay::hand_over(std::mem::take(&mut self.state.borrow_mut().replay));
        let (generation, counter) = {
            let mut state = self.history_import.borrow_mut();
            let generation = state.reset();
            (generation, Arc::clone(&state.generation))
        };
        let ui = self.ui();
        let global = ui.global::<HistoryImport>();
        global.set_phase(1);
        global.set_status(tr!("Reading listening history…").into());

        let work = self.rt.spawn_blocking(move || {
            let cancelled = || counter.load(Ordering::Acquire) != generation;
            let Some(history) = read_history_files(paths, cancelled)? else {
                return api::Result::Ok(None);
            };
            let replay = Replay::load().map_err(|e| tr!("Couldn't read Replay: {}", e))?;
            if cancelled() {
                return api::Result::Ok(None);
            }
            let ranked = replay.importable(&history, local_offset_at);
            api::Result::Ok((!ranked.is_empty()).then_some(ranked))
        });
        let task = self.spawn(work, move |app, result| {
            let mut state = app.history_import.borrow_mut();
            if state.generation.load(Ordering::Acquire) != generation {
                return;
            }
            state.reading = None;
            drop(state);
            match result
                .map_err(|e| tr!("Couldn't read Replay: {}", e))
                .flatten()
            {
                Ok(Some(ranked)) => app.start_history_matching(ranked),
                Ok(None) => app.show_history_empty(),
                Err(e) => app.show_history_message(&e),
            }
        });
        self.history_import.borrow_mut().reading = Some(task);
    }

    fn show_history_empty(&self) {
        self.show_history_message(tr!(
            "Nothing new to add. Replay has these plays already, or they're older than it keeps."
        ));
    }

    fn show_history_message(&self, message: &str) {
        let ui = self.ui();
        let global = ui.global::<HistoryImport>();
        global.set_phase(2);
        global.set_status(message.into());
        global.set_note(SharedString::new());
        global.set_done(false);
        global.set_can_retry(false);
    }

    fn start_history_matching(self: &Rc<Self>, history: ListeningHistory) {
        let note = if history.source() != Some(HistorySource::Spotify) {
            tr!("These don't say how long you listened, so each play counts the whole song.")
        } else {
            ""
        };
        let run = Run::new(history);
        let ui = self.ui();
        let global = ui.global::<HistoryImport>();
        global.set_phase(3);
        global.set_note(note.into());
        global.set_items(ModelRc::from(run.search.items.clone()));
        global.set_saving(false);
        {
            let mut state = self.history_import.borrow_mut();
            state.reset();
            state.run = Some(run);
        }
        self.ask_history_searches();
    }

    /// The open history import's generation and searches.
    pub(in crate::app::library) fn with_history_search<R>(
        &self,
        f: impl FnOnce(u64, &mut SearchRun) -> R,
    ) -> Option<R> {
        let mut state = self.history_import.borrow_mut();
        let generation = state.generation.load(Ordering::Acquire);
        state.run.as_mut().map(|run| f(generation, &mut run.search))
    }

    pub(in crate::app::library) fn ask_history_searches(self: &Rc<Self>) {
        let mut state = self.history_import.borrow_mut();
        let generation = state.generation.load(Ordering::Acquire);
        let Some(run) = state.run.as_mut() else {
            return;
        };
        run.search.ask(self, generation, Self::history_searched);
        let ui = self.ui();
        let global = ui.global::<HistoryImport>();
        global.set_status(run.status().into());
        global.set_progress(run.search.progress());
        global.set_done(run.search.ready());
        global.set_can_retry(run.search.can_retry());
        global.set_saving(run.search.saving);
    }

    fn history_searched(
        self: &Rc<Self>,
        generation: u64,
        search: usize,
        found: api::Result<Vec<Option<Track>>>,
    ) {
        {
            let mut state = self.history_import.borrow_mut();
            if state.generation.load(Ordering::Acquire) != generation {
                return;
            }
            let Some(run) = state.run.as_mut() else {
                return;
            };
            run.search.answer(search, found);
        }
        self.ask_history_searches();
    }

    /// Retries any searches that failed during history matching.
    pub(in crate::app) fn retry_history_import(self: &Rc<Self>) {
        let retried =
            (self.history_import.borrow_mut().run.as_mut()).is_some_and(|run| run.search.retry());
        if retried {
            self.ask_history_searches();
        }
    }

    /// Merges the matched history into `replay.json`, refreshes Replay and toasts the result.
    pub(in crate::app) fn confirm_history_import(self: &Rc<Self>) {
        let (generation, history, found, plays) = {
            let mut state = self.history_import.borrow_mut();
            let generation = state.generation.load(Ordering::Acquire);
            let Some(run) = state.run.as_mut().filter(|run| run.search.ready()) else {
                return;
            };
            run.search.saving = true;
            let plays = run.history.plays().len() as u64;
            (generation, run.history.clone(), run.matched_map(), plays)
        };
        self.ui().global::<HistoryImport>().set_saving(true);
        Replay::hand_over(std::mem::take(&mut self.state.borrow_mut().replay));
        let save = self
            .rt
            .spawn_blocking(move || Replay::save_import(&history, &found, local_offset_at));
        self.spawn(save, move |app, saved| {
            if app
                .history_import
                .borrow()
                .generation
                .load(Ordering::Acquire)
                != generation
            {
                return;
            }
            match saved {
                Ok(Ok(true)) => {
                    app.close_history_import();
                    // Revisions restart on each read, so cached views can't tell.
                    app.state.borrow_mut().replay_cache.clear();
                    super::clear_artist_replay_cache();
                    app.toast(trn!(
                        "Imported {n} play into Replay",
                        "Imported {n} plays into Replay",
                        plays
                    ));
                    let route = app.state.borrow().route.clone();
                    if matches!(route, Route::Replay(_)) {
                        app.navigate(route, false);
                    }
                }
                Ok(Ok(false)) => {
                    app.close_history_import();
                    app.toast(tr!("Nothing new to add"));
                }
                Ok(Err(e)) => {
                    log::warn!("could not save imported history: {e}");
                    if let Some(run) = app.history_import.borrow_mut().run.as_mut() {
                        run.search.saving = false;
                    }
                    app.ui().global::<HistoryImport>().set_saving(false);
                    app.toast(tr!("Couldn't save Replay: {}", e));
                }
                Err(_) => {
                    if let Some(run) = app.history_import.borrow_mut().run.as_mut() {
                        run.search.saving = false;
                    }
                    app.ui().global::<HistoryImport>().set_saving(false);
                    app.toast(tr!("Couldn't save Replay"));
                }
            }
        });
    }

    /// Closes the dialog and cancels any file read, Last.fm fetch or YouTube search.
    pub(in crate::app) fn close_history_import(&self) {
        self.history_import.borrow_mut().reset();
        self.close_import_match(true);
        self.ui().global::<HistoryImport>().set_open(false);
    }

    /// Drops the items model once the close animation finishes.
    pub(in crate::app) fn history_import_closed(&self) {
        let ui = self.ui();
        let global = ui.global::<HistoryImport>();
        if !global.get_open() {
            global.set_items(ModelRc::default());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::library::import::Found;

    #[test]
    fn caps_searched_rows_at_top_300_and_tracks_progress() {
        let mut history = ListeningHistory::with_source(HistorySource::Spotify);
        for i in 0..350 {
            history.append(&format!("Song {i}"), "Band", "Record", 1_760_000_000 + i);
        }
        let replay = Replay::default();
        let ranked = replay.importable(&history, |_| time::UtcOffset::UTC);
        let mut run = Run::new(ranked);
        assert_eq!(run.search.rows.len(), MAX_SEARCHED);
        assert_eq!(run.search.progress(), 0.0);

        let track = Track {
            id: "dQw4w9WgXcQ".into(),
            title: run.search.rows[0].title.clone(),
            ..Default::default()
        };
        run.search.settle(0, Found::Song(track.clone()));
        assert!(run.search.progress() > 0.0);
        let matched = run.matched_map();
        assert_eq!(matched.len(), 1);
        assert_eq!(
            matched
                .get(&SongKey::from_row(&run.search.rows[0]))
                .map(|t| t.id.as_str()),
            Some("dQw4w9WgXcQ")
        );
    }

    #[test]
    fn paced_lastfm_import_caps_concurrency_and_appends_pages_in_exact_order() {
        use std::sync::atomic::{AtomicBool, AtomicUsize};

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            let active = Arc::new(AtomicUsize::new(0));
            let peak = Arc::new(AtomicUsize::new(0));
            let rate_limited_once = Arc::new(AtomicBool::new(false));
            let total = 8u32;

            let fetch = {
                let active = Arc::clone(&active);
                let peak = Arc::clone(&peak);
                let rl = Arc::clone(&rate_limited_once);
                Arc::new(move |page: u32| {
                    let active = Arc::clone(&active);
                    let peak = Arc::clone(&peak);
                    let rl = Arc::clone(&rl);
                    async move {
                        let now_active = active.fetch_add(1, Ordering::AcqRel) + 1;
                        peak.fetch_max(now_active, Ordering::AcqRel);
                        // Finish later pages faster to verify BTreeMap reorders cleanly.
                        let delay_ms = u64::from((total + 1).saturating_sub(page)) * 2;
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                        active.fetch_sub(1, Ordering::AcqRel);
                        if page == 3 && !rl.swap(true, Ordering::AcqRel) {
                            return Err(ScrobbleError::RateLimited(Duration::from_millis(5)));
                        }
                        Ok(lastfm::RecentPage {
                            tracks: vec![lastfm::RecentTrack {
                                title: format!("Track {page}"),
                                artist: "Band".into(),
                                album: "Album".into(),
                                timestamp: 1_760_000_000 - i64::from(page) * 60,
                            }],
                            page,
                            total_pages: total,
                        })
                    }
                })
            };

            let progress = Arc::new(Mutex::new(Vec::new()));
            let p_ref = Arc::clone(&progress);
            let history = fetch_lastfm_pages(Duration::ZERO, fetch, move |done, total| {
                p_ref.lock().unwrap().push((done, total));
            })
            .await
            .unwrap();

            assert!(peak.load(Ordering::Acquire) <= MAX_PAGE_CONCURRENCY);
            assert!(peak.load(Ordering::Acquire) >= 2);
            assert_eq!(history.plays().len(), total as usize);
            let expected_ts: Vec<i64> = (1..=total)
                .map(|p| 1_760_000_000 - i64::from(p) * 60)
                .collect();
            let got_ts: Vec<i64> = history.plays().iter().map(|p| p.at).collect();
            assert_eq!(got_ts, expected_ts, "pages must append in exact order");
            assert_eq!(
                progress.lock().unwrap().last().copied(),
                Some((total, total))
            );
        });
    }
}
