//! Hover prefetch off metered connections: resolves the song row the pointer
//! rests on so clicking it starts straight away, cancelling cleanly on leave.

use std::{
    cell::Cell,
    collections::HashSet,
    rc::Rc,
    time::{Duration, Instant},
};

use slint::Timer;
use tokio::task::AbortHandle;

use crate::{app::App, audio_cache::AudioCache};

/// The pointer rests this long on a row before its song is resolved.
const GUESS_AFTER: Duration = Duration::from_millis(800);
/// At most this many rows warmed a minute, as a burst of requests draws
/// YouTube's bot checks onto real plays.
const GUESSES: u8 = 6;
const GUESS_WINDOW: Duration = Duration::from_secs(60);

/// The song row the pointer rests on, warmed once it stays.
#[derive(Default)]
pub(in crate::app) struct Guess {
    row: Cell<Option<(usize, usize)>>,
    timer: Timer,
    /// Bumped whenever a guess starts or is forgotten so late callbacks drop cleanly.
    generation: Cell<u64>,
    /// Its song, held among those prefetching, and its resolve, aborted on
    /// leave, skip, stop, or power saver.
    resolving: Cell<Option<(String, AbortHandle)>>,
    /// When the window counted began, and the rows warmed in it.
    warms: Cell<Option<(Instant, u8)>>,
}

/// `warms` with one more, or `None` once the window is full.
fn warm_counted(warms: Option<(Instant, u8)>, now: Instant) -> Option<(Instant, u8)> {
    match warms {
        Some((since, count)) if now.duration_since(since) < GUESS_WINDOW => {
            (count < GUESSES).then_some((since, count + 1))
        }
        _ => Some((now, 1)),
    }
}

impl Guess {
    /// Clears hover state, bumps generation, and aborts any in-flight resolve.
    fn clear_pending(&self, prefetching: &mut HashSet<String>) {
        self.row.set(None);
        self.generation.set(self.generation.get().wrapping_add(1));
        self.abort_resolving(prefetching);
    }

    fn abort_resolving(&self, prefetching: &mut HashSet<String>) {
        if let Some((old, resolving)) = self.resolving.take() {
            resolving.abort();
            prefetching.remove(&old);
        }
    }
}

impl App {
    /// The pointer entering or leaving a song row, by its section and index.
    /// A leave ends only its own row, as the next row's enter may come first.
    pub(in crate::app) fn hover_track(self: &Rc<Self>, section: usize, index: usize, on: bool) {
        let guess = &self.guess;
        let row = Some((section, index));
        if !on {
            if guess.row.get() == row {
                self.forget_guess();
            }
            return;
        }
        if self.skips_prefetch() {
            self.forget_guess();
            return;
        }
        if guess.row.get() == row {
            return;
        }
        // Moving to another row cancels any prior row's in-flight resolve straight away.
        self.forget_guess();
        guess.row.set(row);
        self.after(&guess.timer, GUESS_AFTER, |app| app.warm_guess());
    }

    /// Stops waiting on a row and aborts any in-flight hover resolve cleanly.
    pub(in crate::app) fn forget_guess(&self) {
        self.guess.timer.stop();
        self.guess
            .clear_pending(&mut self.state.borrow_mut().playback.prefetching);
    }

    /// Resolves the song under the pointer and fetches its first bytes, so a
    /// click on it starts at once.
    fn warm_guess(self: &Rc<Self>) {
        if self.skips_prefetch() {
            return;
        }
        let Some((section, index)) = self.guess.row.get() else {
            return;
        };
        let Some(track) = self.section_track(section, index) else {
            return;
        };
        // Skip tracks already held locally or in the audio cache before spending a quota slot.
        if track.is_local()
            || track.video
            || self.has_own_flac(&track)
            || AudioCache::default().is_ready_complete(&track.id)
        {
            return;
        }
        let generation = {
            let state = &mut *self.state.borrow_mut();
            let playback = &mut state.playback;
            // Never one playing, held or on its way, or downloaded.
            if state.downloads.contains(&track.id)
                || state.queue.current().is_some_and(|t| t.id == track.id)
                || playback.has_prefetched(&track.id)
                || playback.prefetching.contains(&track.id)
            {
                return;
            }
            let Some(warms) = warm_counted(self.guess.warms.get(), Instant::now()) else {
                return;
            };
            self.guess.warms.set(Some(warms));
            self.guess.abort_resolving(&mut playback.prefetching);
            let generation = self.guess.generation.get().wrapping_add(1);
            self.guess.generation.set(generation);
            // Keeps the next song's prefetch from resolving the same track twice.
            playback.prefetching.insert(track.id.clone());
            generation
        };
        let resolve = self.resolve_future(&track, None, true);
        let id = track.id;
        let asked = id.clone();
        let resolving = self.spawn(resolve, move |app, result| {
            if app.guess.generation.get() != generation {
                return;
            }
            if let Some(other) = (app.guess.resolving.take()).filter(|(song, _)| *song != id) {
                app.guess.resolving.set(Some(other));
            }
            app.state.borrow_mut().playback.prefetching.remove(&id);
            let stream = match result {
                Ok(stream) if stream.file.is_none() => stream,
                Ok(_) => return,
                Err(e) => {
                    log::debug!("{id}: could not warm it: {e}");
                    return;
                }
            };
            if app.skips_prefetch() {
                return;
            }
            if !app.stopped() {
                app.warm_stream(&stream);
            }
            let state = &mut *app.state.borrow_mut();
            // The next song's first bytes stay for it.
            let next = state.queue.peek_next().map(|t| t.id.as_str());
            state.playback.store_prefetched(id, stream, next);
        });
        self.guess.resolving.set(Some((asked, resolving)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warms_a_few_rows_a_minute() {
        let start = Instant::now();
        let mut warms = None;
        for _ in 0..GUESSES {
            warms = warm_counted(warms, start);
        }
        assert_eq!(warms, Some((start, GUESSES)));
        assert_eq!(warm_counted(warms, start + GUESS_WINDOW / 2), None);
        let later = start + GUESS_WINDOW;
        assert_eq!(warm_counted(warms, later), Some((later, 1)), "a new minute");
    }

    #[test]
    fn forget_guess_aborts_in_flight_resolve_and_cleans_prefetching() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let task = rt.spawn(std::future::pending::<()>());
        let handle = task.abort_handle();

        let guess = Guess::default();
        guess.row.set(Some((1, 2)));
        guess.resolving.set(Some(("song-a".into(), handle)));
        let mut prefetching = HashSet::from(["song-a".to_owned(), "song-b".to_owned()]);
        let gen_before = guess.generation.get();

        guess.clear_pending(&mut prefetching);

        assert_eq!(guess.row.get(), None);
        assert_ne!(guess.generation.get(), gen_before);
        assert!(guess.resolving.take().is_none());
        assert!(!prefetching.contains("song-a"));
        assert!(prefetching.contains("song-b"), "unrelated entry stays");
        assert!(rt.block_on(task).unwrap_err().is_cancelled());
    }
}
