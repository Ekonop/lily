//! Smart Shuffle mixes recommendations, from the radio of one of the queue's
//! tracks, in after every few of the user's own, marked so they can be taken out.

use std::{
    collections::{HashSet, VecDeque},
    rc::Rc,
};

use tokio::task::AbortHandle;

use crate::app::{
    App, State,
    state::{Ratings, leaves_out},
};
use crate::{api::Track, queue::Queue, settings::Settings};

/// The user's own tracks between two recommendations.
const GAP_MIN: usize = 3;
const GAP_MAX: usize = 4;
/// How many of the user's own tracks ahead get their recommendations; the
/// rest follow as the queue runs, so a long playlist never asks for all.
const LOOKAHEAD: usize = 8;
/// Recently played songs that are not recommended again.
const RECENT: usize = 100;

#[derive(Default)]
pub(in crate::app) struct Smart {
    /// Bumped when the queue is replaced or Smart Shuffle turned off, so a
    /// batch asked for an earlier queue is dropped as it arrives.
    generation: u64,
    fetching: bool,
    /// Recommendations fetched and not yet placed.
    pool: VecDeque<Track>,
    /// Own tracks to pass before the next recommendation; zero picks anew.
    gap: usize,
    /// IDs in the queue or recently played, rebuilt when the queue changed
    /// under it, so each check is a lookup.
    known: HashSet<String>,
    known_revision: Option<u64>,
    /// Seeds whose radio yielded zero usable tracks, skipped until reset.
    tried_seeds: HashSet<String>,
    /// In-flight recommendation radio task, aborted on reset or toggle-off.
    fetch: Option<AbortHandle>,
}

impl Smart {
    pub(in crate::app) fn reset(&mut self) {
        self.generation += 1;
        self.fetching = false;
        if let Some(handle) = self.fetch.take() {
            handle.abort();
        }
        self.pool.clear();
        self.tried_seeds.clear();
        self.gap = 0;
        // A swapped-in queue can reuse a revision number, so rebuild the known IDs.
        self.known_revision = None;
    }

    /// Merges a finished radio batch into the pool, recording exhausted seeds.
    fn receive(
        &mut self,
        seed_id: String,
        tracks: Option<Vec<Track>>,
        settings: &Settings,
        ratings: &Ratings,
        generation: u64,
    ) -> bool {
        if self.generation != generation {
            return false;
        }
        self.fetching = false;
        self.fetch = None;
        let Some(tracks) = tracks else {
            return false;
        };
        let before = self.pool.len();
        let known = &self.known;
        self.pool.extend(tracks.into_iter().filter(|t| {
            !known.contains(&t.id) && !leaves_out(settings, ratings, t) && !t.is_episode()
        }));
        if self.pool.len() == before {
            self.tried_seeds.insert(seed_id);
        }
        !self.pool.is_empty()
    }

    /// Checks blocks, the explicit filter and dislikes as each is placed, so
    /// one left out since its batch arrived is skipped too.
    fn fresh(&mut self, settings: &Settings, ratings: &Ratings) -> Option<Track> {
        while let Some(track) = self.pool.pop_front() {
            if !self.known.contains(&track.id) && !leaves_out(settings, ratings, &track) {
                return Some(track);
            }
        }
        None
    }

    fn fill_known(&mut self, queue: &Queue<Track>, recent: impl Iterator<Item = String>) {
        if self.known_revision == Some(queue.revision()) {
            return;
        }
        self.known = queue.items().map(|t| t.id.clone()).chain(recent).collect();
        self.known_revision = Some(queue.revision());
    }
}

/// One of the user's own tracks with a radio: no local file, upload, episode,
/// track left out, or seed already exhausted.
fn seed(
    queue: &mut Queue<Track>,
    settings: &Settings,
    ratings: &Ratings,
    tried: &HashSet<String>,
) -> Option<String> {
    let seeds = |(t, r): &(&Track, bool)| {
        !r && t.seeds_radio() && !tried.contains(&t.id) && !leaves_out(settings, ratings, t)
    };
    let own = queue.entries().filter(seeds).count();
    if own == 0 {
        return None;
    }
    let pick = queue.random_below(own);
    queue
        .entries()
        .filter(seeds)
        .nth(pick)
        .map(|(t, _)| t.id.clone())
}

impl App {
    /// Puts recommendations among the upcoming tracks where they are due,
    /// and asks for a batch when the pool runs dry.
    pub(in crate::app) fn smart_top_up(self: &Rc<Self>) {
        // Inserting now would shift the places Undo puts songs back to, and Replay stays isolated.
        if self.is_playing_story_soundtrack() || self.queue_edit_held() {
            return;
        }
        let (before, inserted, fetch) = {
            let mut state = self.state.borrow_mut();
            if !state.settings.smart_shuffle {
                return;
            }
            let State {
                queue,
                smart,
                history,
                settings,
                ratings,
                ..
            } = &mut *state;
            let Some(current) = queue.current_index() else {
                return;
            };
            if smart.fetching {
                return;
            }
            smart.fill_known(queue, history.tracks().take(RECENT).map(|t| t.id.clone()));
            let mut run = usize::from(!queue.is_recommended(current));
            let mut ahead = 0;
            // Never among the songs the user queued.
            let mut index = queue.queued_end();
            let before = queue.revision();
            // Ascending, each counting the ones before it, so the panel can
            // put them into its rows in this order.
            let mut inserted = Vec::new();
            let mut dry = false;
            // Only before one of the user's own tracks, never after the last:
            // a cleared queue stays clear, and autoplay takes over at the end.
            while index < queue.len() && ahead < LOOKAHEAD {
                if queue.is_recommended(index) {
                    run = 0;
                    index += 1;
                    continue;
                }
                if smart.gap == 0 {
                    smart.gap = GAP_MIN + queue.random_below(GAP_MAX - GAP_MIN + 1);
                }
                if run >= smart.gap {
                    let Some(track) = smart.fresh(settings, ratings) else {
                        dry = true;
                        break;
                    };
                    smart.known.insert(track.id.clone());
                    queue.insert_recommended(index, track);
                    inserted.push(index);
                    smart.gap = 0;
                    run = 0;
                    index += 1;
                    continue;
                }
                run += 1;
                ahead += 1;
                index += 1;
            }
            smart.known_revision = Some(queue.revision());
            // Asked only when dry, as the prefetch check queries Windows.
            let fetch = (dry && !self.skips_prefetch())
                .then(|| seed(queue, settings, ratings, &smart.tried_seeds))
                .flatten()
                .map(|seed| {
                    smart.fetching = true;
                    (seed, smart.generation)
                });
            (before, inserted, fetch)
        };
        if !inserted.is_empty() {
            self.queue_recommended(before, &inserted);
        }
        if let Some((seed, generation)) = fetch {
            self.smart_fetch(seed, generation);
        }
    }

    fn smart_fetch(self: &Rc<Self>, seed: String, generation: u64) {
        let api = self.api.clone();
        let seed_id = seed.clone();
        let handle = self.spawn(
            async move { api.track_radio(&seed).await },
            move |app, result| {
                let tracks = match result {
                    Ok(tracks) => Some(tracks),
                    Err(e) => {
                        log::debug!("smart shuffle could not fetch recommendations: {e}");
                        None
                    }
                };
                let fresh = {
                    let mut state = app.state.borrow_mut();
                    let State {
                        smart,
                        settings,
                        ratings,
                        ..
                    } = &mut *state;
                    smart.receive(seed_id, tracks, settings, ratings, generation)
                };
                // Nothing new means nothing to place; the next track start
                // asks again from another seed.
                if fresh {
                    app.prefetch_next();
                }
            },
        );
        let smart = &mut self.state.borrow_mut().smart;
        if let Some(old) = smart.fetch.replace(handle) {
            old.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{ArtistRef, Rating};
    use crate::settings::{Blocked, ExplicitFilter};

    fn song(id: &str) -> Track {
        Track {
            id: id.into(),
            artists: vec![ArtistRef {
                id: Some(format!("UC{id}")),
                name: format!("Artist {id}"),
            }],
            ..Default::default()
        }
    }

    fn blocking(ids: impl IntoIterator<Item = String>) -> Blocked {
        ids.into_iter()
            .map(|id| ArtistRef {
                id: Some(format!("UC{id}")),
                name: format!("Artist {id}"),
            })
            .collect()
    }

    #[test]
    fn leaves_blocked_artists_songs_and_explicit_out_of_seeds_and_picks() {
        let mut queue = Queue::with_seed(7);
        queue.set((0..20).map(|i| song(&i.to_string())).collect(), 0, false);
        let mut settings = Settings {
            blocked_artists: blocking((0..20).filter(|&i| i != 3).map(|i| i.to_string())),
            ..Settings::default()
        };
        let empty = HashSet::new();
        let unrated = Ratings::new();
        for _ in 0..10 {
            assert_eq!(
                seed(&mut queue, &settings, &unrated, &empty).as_deref(),
                Some("3")
            );
        }
        settings.blocked_artists = blocking((0..20).map(|i| i.to_string()));
        assert_eq!(seed(&mut queue, &settings, &unrated, &empty), None);

        // Blocked songs and explicit tracks are skipped as both seeds and picks.
        let blocked_song = song("blocked");
        let explicit_song = Track {
            explicit: true,
            ..song("explicit")
        };
        let clean_song = song("clean");
        let mut queue = Queue::with_seed(11);
        queue.set(
            vec![
                blocked_song.clone(),
                explicit_song.clone(),
                clean_song.clone(),
            ],
            0,
            false,
        );
        let mut settings = Settings {
            explicit_filter: ExplicitFilter::Skip,
            ..Settings::default()
        };
        settings.blocked_songs.block(&blocked_song);
        for _ in 0..10 {
            assert_eq!(
                seed(&mut queue, &settings, &unrated, &empty).as_deref(),
                Some("clean")
            );
        }

        let mut smart = Smart::default();
        smart.pool.extend([
            song("artist-blocked"),
            blocked_song.clone(),
            explicit_song.clone(),
            clean_song.clone(),
        ]);
        settings.blocked_artists = blocking(["artist-blocked".to_owned()]);
        assert_eq!(
            smart.fresh(&settings, &unrated).map(|t| t.id).as_deref(),
            Some("clean")
        );
        assert_eq!(smart.fresh(&settings, &unrated), None);

        // ExplicitFilter::Hide skips explicit picks too; Off lets them through.
        settings.explicit_filter = ExplicitFilter::Hide;
        assert!(leaves_out(&settings, &unrated, &explicit_song));
        settings.explicit_filter = ExplicitFilter::Off;
        assert!(!leaves_out(&settings, &unrated, &explicit_song));
        smart.pool.push_back(explicit_song);
        assert_eq!(
            smart.fresh(&settings, &unrated).map(|t| t.id).as_deref(),
            Some("explicit")
        );
    }

    #[test]
    fn leaves_disliked_songs_out_with_this_sessions_rating_first() {
        let listed = Track {
            rating: Rating::Dislike,
            ..song("listed")
        };
        let mut settings = Settings::default();
        let mut ratings = Ratings::from([("rated".to_owned(), Rating::Dislike)]);
        let mut smart = Smart::default();
        smart
            .pool
            .extend([listed.clone(), song("rated"), song("clean")]);
        assert_eq!(
            smart.fresh(&settings, &ratings).map(|t| t.id).as_deref(),
            Some("clean")
        );

        // Taken back this session, or the setting off, lets it through.
        ratings.insert("listed".to_owned(), Rating::None);
        assert!(!leaves_out(&settings, &ratings, &listed));
        ratings.clear();
        settings.skip_disliked = false;
        assert!(!leaves_out(&settings, &ratings, &listed));
    }

    #[test]
    fn records_exhausted_seeds_and_aborts_in_flight_fetch_on_reset() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let task = rt.spawn(std::future::pending::<()>());
        let mut smart = Smart {
            fetching: true,
            fetch: Some(task.abort_handle()),
            known: HashSet::from(["already".to_owned()]),
            ..Smart::default()
        };
        let settings = Settings::default();
        let unrated = Ratings::new();
        let mut queue = Queue::with_seed(5);
        queue.set(vec![song("s1"), song("s2")], 0, false);

        // Transient error does not poison tried_seeds.
        assert!(!smart.receive("s1".into(), None, &settings, &unrated, 0));
        assert!(!smart.tried_seeds.contains("s1"));

        // Empty usable batch after filtering records s1 as exhausted so s2 is picked next.
        let batch = Some(vec![song("already")]);
        assert!(!smart.receive("s1".into(), batch, &settings, &unrated, 0));
        assert!(smart.tried_seeds.contains("s1"));
        for _ in 0..10 {
            assert_eq!(
                seed(&mut queue, &settings, &unrated, &smart.tried_seeds).as_deref(),
                Some("s2")
            );
        }

        // Reset aborts any in-flight handle and clears tried_seeds.
        let task2 = rt.spawn(std::future::pending::<()>());
        smart.fetch = Some(task2.abort_handle());
        smart.reset();
        assert!(smart.tried_seeds.is_empty());
        assert!(smart.fetch.is_none());
        assert!(rt.block_on(task2).unwrap_err().is_cancelled());
        task.abort();
    }
}
