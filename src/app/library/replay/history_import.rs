//! Listening history import into Replay from Spotify JSON exports, Google
//! Takeout `watch-history.json` or a public Last.fm account.

use std::{
    collections::HashMap,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use slint::{ComponentHandle, ModelRc, SharedString};
use tokio::task::AbortHandle;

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
    settings::{Replay, local_offset_at},
};

/// Top unmatched songs searched on YouTube Music; the rest still add their time.
const MAX_SEARCHED: usize = 300;
/// Safety cap on Last.fm pagination (500 * 200 = 100k scrobbles).
const MAX_LASTFM_PAGES: u32 = 500;
const LASTFM_PAGE_LIMIT: u32 = 200;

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
                let mut history = ListeningHistory::with_source(HistorySource::LastFm);
                let mut page = 1u32;
                loop {
                    let resp = lastfm::recent_tracks_in(
                        &username,
                        Some(from),
                        Some(to),
                        page,
                        LASTFM_PAGE_LIMIT,
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                    history.append_lastfm(&resp.tracks);
                    let total = resp.total_pages;
                    if total > 1 {
                        let c = Arc::clone(&counter);
                        let msg = tr!("Read {} of {} pages from Last.fm", page, total);
                        let _ = weak_ui.upgrade_in_event_loop(move |ui| {
                            if c.load(Ordering::Acquire) == generation {
                                ui.global::<HistoryImport>().set_status(msg.into());
                            }
                        });
                    }
                    if total == 0
                        || page >= total
                        || page >= MAX_LASTFM_PAGES
                        || resp.tracks.is_empty()
                    {
                        break;
                    }
                    page += 1;
                }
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
}
