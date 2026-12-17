//! Blocking artists from the menus, which leaves their songs out of what
//! plays unless chosen, and unblocking them from Settings; likewise the
//! artists the AI music list names.

use std::{cell::Cell, collections::HashSet, rc::Rc, time::Duration};

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use super::pins::find_card;
use crate::{
    BlockedSongItem, HiddenCardItem, SettingsExtras,
    api::{ArtistRef, CardKind, Route, Track},
    app::{
        App,
        browse::actions::{card_kind, find_song, row_track},
        playback::take_matching,
        undo::Edit,
    },
    i18n::tr,
    settings::{Blocked, BlockedSongs, ExplicitFilter, HiddenCard, HiddenListenAgain},
};

/// The AI music list is asked for again this long after a failure, doubling
/// for each in a row up to a day.
const AI_ARTISTS_RETRY: Duration = Duration::from_secs(15 * 60);

/// Whether this load purges the queue, and whether a fresh list is still owed.
fn ai_purge_decision(owed: bool, due: Option<Duration>) -> (bool, bool) {
    let purge = owed && due.is_some();
    let still_owed = owed && due.is_none_or(|d| d.is_zero());
    (purge, still_owed)
}

/// The song asked about for `entry`: itself, or a swappable video's `known` song version.
/// None for what plays whatever its label: uploads, episodes, files, spared or `picked` songs.
fn ai_label_song<'a>(
    entry: &'a Track,
    known: Option<&'a Track>,
    may_swap: bool,
    spared: &Blocked,
    picked: impl Fn(&str) -> bool,
) -> Option<&'a Track> {
    if entry.upload || entry.is_episode() || entry.is_local() {
        return None;
    }
    let song = if entry.video {
        known.filter(|_| may_swap)?
    } else {
        entry
    };
    let by_spared = |t: &Track| t.artists.iter().any(|a| spared.matches(a));
    let asks = !song.video
        && !by_spared(song)
        && !by_spared(entry)
        && !picked(&song.id)
        && !picked(&entry.id);
    asks.then_some(song)
}

/// Song IDs whose in-flight AI tag lookups stay alive: current, next and their song versions.
fn ai_tag_keep_ids(
    current: Option<&Track>,
    next: Option<&Track>,
    versions: &crate::settings::Versions,
    song_versions: &crate::settings::SongVersionsCache,
) -> HashSet<String> {
    let mut keep = HashSet::with_capacity(4);
    let mut add = |track: &Track| {
        keep.insert(track.id.clone());
        if track.video
            && let Some(Some(song)) = song_versions.peek(&track.id)
        {
            keep.insert(song.id.clone());
        }
    };
    if let Some(current) = current {
        add(current);
    }
    if let Some(next) = next {
        add(next);
        if let Some(picked) = versions.version(&next.id) {
            add(picked);
        }
    }
    keep
}

/// "Mark {artist} as not AI", or "as AI" once spared, or empty for none.
fn spare_label(blocked: &Blocked, track: Option<&Track>) -> SharedString {
    match track.and_then(|t| blocked.ai_artist(t)) {
        Some((artist, false)) => tr!("Mark {} as not AI", artist.name).into(),
        Some((artist, true)) => tr!("Mark {} as AI", artist.name).into(),
        None => SharedString::new(),
    }
}

fn hidden_card_items(hidden: &HiddenListenAgain) -> Vec<HiddenCardItem> {
    hidden
        .cards()
        .iter()
        .map(|card| HiddenCardItem {
            title: card.title.as_str().into(),
            subtitle: card.subtitle.as_str().into(),
        })
        .collect()
}

impl App {
    /// The artist a menu blocks: a song's first, an artist card's, pinned
    /// ones too, or the artist page's from `"header"`. Song rows go by
    /// `track_artist`.
    pub(in crate::app) fn artist_of(&self, kind: &str, id: &str) -> Option<ArtistRef> {
        let state = self.state.borrow();
        match kind {
            "header" => state.page.header.as_ref().and_then(|h| {
                Some(ArtistRef {
                    id: Some(h.artist_id.clone()?),
                    name: h.title.clone(),
                })
            }),
            // An uploaded artist is the account's own tags: no one to block.
            "artist" if crate::api::is_upload_page(id) => None,
            "artist" => find_card(&state, CardKind::Artist, id).map(|c| ArtistRef {
                id: Some(c.id.clone()),
                name: c.title.clone(),
            }),
            "song" => find_song(&state, id).and_then(|t| t.artists.first().cloned()),
            _ => None,
        }
    }

    /// The menu entry for the artist a "block" acts on, or none.
    pub(in crate::app) fn block_label(&self, artist: Option<ArtistRef>) -> SharedString {
        let Some(artist) = artist else {
            return SharedString::new();
        };
        let blocked = self
            .state
            .borrow()
            .settings
            .blocked_artists
            .matches(&artist);
        if blocked {
            tr!("Unblock {}", artist.name).into()
        } else {
            tr!("Block {}", artist.name).into()
        }
    }

    pub(in crate::app) fn toggle_block(self: &Rc<Self>, artist: Option<ArtistRef>) {
        let Some(artist) = artist else { return };
        let mut blocked = false;
        self.update_settings(|s| blocked = s.blocked_artists.toggle(artist.clone()));
        self.show_blocked();
        if blocked {
            self.toast(tr!("Blocked {}", artist.name));
            self.leave_out_blocked(artist);
        } else {
            self.toast(tr!("Unblocked {}", artist.name));
        }
    }

    /// From Settings, without a toast, as the row going says as much.
    pub(in crate::app) fn unblock_at(&self, index: usize) {
        let artist = (self.state.borrow().settings.blocked_artists.artists())
            .get(index)
            .cloned();
        if let Some(artist) = artist {
            self.update_settings(|s| {
                s.blocked_artists.toggle(artist);
            });
            self.show_blocked();
        }
    }

    /// Unblocks a single song from Settings without a toast.
    pub(in crate::app) fn unblock_song_at(&self, index: usize) {
        let id = self
            .state
            .borrow()
            .settings
            .blocked_songs
            .songs()
            .get(index)
            .map(|s| s.id.clone());
        if let Some(id) = id {
            self.update_settings(|s| {
                s.blocked_songs.unblock(&id);
            });
            self.show_blocked();
        }
    }

    /// From a Listen again card's menu, with Undo.
    pub(in crate::app) fn hide_from_listen_again(self: &Rc<Self>, kind: &str, id: &str) {
        let Some(kind) = card_kind(kind) else { return };
        let card = {
            let state = self.state.borrow();
            find_card(&state, kind, id)
                .filter(|c| {
                    !c.id.is_empty()
                        && !state
                            .settings
                            .hidden_from_listen_again
                            .contains(c.kind, &c.id)
                })
                .cloned()
        };
        let Some(card) = card else { return };
        let mut hidden = None;
        self.update_settings(|s| {
            hidden = s.hidden_from_listen_again.hide(&card);
        });
        let Some(hidden) = hidden else { return };
        self.show_blocked();
        self.reshow_home();
        self.offer_undo(
            tr!("Removed from Listen again").into(),
            Edit::HideListenAgain(hidden),
        );
    }

    /// From the Undo toast.
    pub(in crate::app) fn restore_listen_again(self: &Rc<Self>, card: &HiddenCard) {
        if !self
            .state
            .borrow()
            .settings
            .hidden_from_listen_again
            .contains(card.kind, &card.id)
        {
            return;
        }
        let mut restored = false;
        self.update_settings(|s| {
            restored = s.hidden_from_listen_again.restore(card.kind, &card.id);
        });
        if restored {
            self.show_blocked();
            self.reshow_home();
        }
    }

    /// From Settings, without a toast, as the row going says as much.
    pub(in crate::app) fn restore_listen_again_at(self: &Rc<Self>, index: usize) {
        if index
            >= self
                .state
                .borrow()
                .settings
                .hidden_from_listen_again
                .cards()
                .len()
        {
            return;
        }
        let mut restored = false;
        self.update_settings(|s| {
            restored = s.hidden_from_listen_again.restore_at(index);
        });
        if restored {
            self.show_blocked();
            self.reshow_home();
        }
    }

    /// Redrawn from the cached page, so Listen again changes without a fetch.
    fn reshow_home(self: &Rc<Self>) {
        let on_home = self.state.borrow().route == Route::Home;
        if on_home {
            self.reshow_page();
        }
    }

    pub(in crate::app) fn show_blocked(&self) {
        let (artists, songs, hidden) = {
            let settings = &self.state.borrow().settings;
            let artists: Vec<SharedString> = settings
                .blocked_artists
                .artists()
                .iter()
                .map(|a| a.name.as_str().into())
                .collect();
            let songs: Vec<BlockedSongItem> = settings
                .blocked_songs
                .songs()
                .iter()
                .map(|song| BlockedSongItem {
                    title: song.title.as_str().into(),
                    artists: song.artists.as_str().into(),
                })
                .collect();
            let hidden = hidden_card_items(&settings.hidden_from_listen_again);
            (artists, songs, hidden)
        };
        let ui = self.ui();
        ui.set_blocked_artists(ModelRc::new(VecModel::from(artists)));
        let prefs = ui.global::<SettingsExtras>();
        prefs.set_blocked_songs(ModelRc::new(VecModel::from(songs)));
        prefs.set_hidden_listen_again(ModelRc::new(VecModel::from(hidden)));
    }

    /// Updates how explicit songs are handled, purging queued copies and reloading if Hide changes.
    pub(in crate::app) fn set_explicit_filter(self: &Rc<Self>, index: i32) {
        let filter = ExplicitFilter::from_index(index);
        let old = self.state.borrow().settings.explicit_filter;
        if filter == old {
            return;
        }
        self.update_settings(|s| s.explicit_filter = filter);
        if self.follow_explicit_filter(old, filter) {
            self.reload();
        }
    }

    /// Purges queued explicit songs after the filter changed. When Hide flips it
    /// drops cached pages and returns true, and the caller owes a reload.
    pub(in crate::app) fn follow_explicit_filter(
        self: &Rc<Self>,
        old: ExplicitFilter,
        new: ExplicitFilter,
    ) -> bool {
        if new != ExplicitFilter::Off {
            self.leave_out_explicit();
        }
        let flipped = new.hides_explicit() != old.hides_explicit();
        if flipped {
            self.state.borrow_mut().page_cache.clear();
        }
        flipped
    }

    /// Takes `songs` out of the queue, sparing the current track.
    pub(in crate::app) fn leave_out_blocked_songs(self: &Rc<Self>, songs: &BlockedSongs) {
        if !songs.is_empty() {
            self.leave_out(|t| songs.has(t));
        }
    }

    /// Takes explicit songs out of the queue, sparing the current track.
    pub(in crate::app) fn leave_out_explicit(self: &Rc<Self>) {
        self.leave_out(|t| t.explicit);
    }

    /// From Settings: on once its popup is confirmed, off at once.
    pub(in crate::app) fn set_block_ai(self: &Rc<Self>, on: bool) {
        self.update_settings(|s| {
            s.block_ai = on;
            if !on {
                // Forgets the list and YouTube's labels until it's back on.
                s.blocked_artists.hold_ai(None);
            }
        });
        self.ai_artists_failures.set(0);
        self.ai_artists_purge_owed.set(on);
        if on {
            self.load_ai_artists(true);
            self.check_ai_label_next();
        } else {
            self.ai_artists_timer.stop();
            if let Some(load) = self.ai_artists_load.take() {
                load.abort();
            }
            let state = &mut *self.state.borrow_mut();
            state
                .ai_label_looking
                .drain()
                .for_each(|(_, (handle, _))| handle.abort());
            state.ai_unlabelled.clear();
        }
    }

    /// Asks about the song coming up, never the one playing, which plays on;
    /// only as prefetching would, being ahead of time.
    fn check_ai_label_next(self: &Rc<Self>) {
        let next = {
            let state = self.state.borrow();
            let current = state.queue.current().map(|t| t.id.as_str());
            (state.queue.peek_next())
                .filter(|t| Some(t.id.as_str()) != current)
                .cloned()
        };
        if let Some(next) = next.filter(|_| !self.skips_prefetch()) {
            // The version picked by hand plays, so it's the one judged.
            let next = self.with_picked_version(next);
            self.check_ai_label(&next, false);
        }
    }

    /// Asks once a session whether YouTube labels a song AI (a video by its song version);
    /// a failure is retried once as it starts. True when it took `entry` out at once.
    pub(in crate::app) fn check_ai_label(self: &Rc<Self>, entry: &Track, starting: bool) -> bool {
        if !self.state.borrow().settings.block_ai {
            return false;
        }
        let may_swap = self.may_swap(entry);
        let (song_id, ids, found, retrying) = {
            let mut guard = self.state.borrow_mut();
            let state = &mut *guard;
            let known = (entry.video)
                .then(|| state.song_versions.peek(&entry.id))
                .flatten()
                .flatten();
            let picked = |id: &str| id == state.playback.picked || state.versions.is_picked(id);
            let spared = &state.settings.spared_artists;
            let Some(song) = ai_label_song(entry, known, may_swap, spared, picked) else {
                return false;
            };
            let song_id = song.id.clone();
            let found = state.settings.blocked_artists.is_tagged(&song_id);
            if found && state.settings.blocked_artists.is_tagged(&entry.id) {
                return false;
            }
            // Blocked some other way, the song never replaces the video, which plays as itself.
            if !found && entry.video && state.leaves_out(song) {
                return false;
            }
            let retrying = match state.ai_unlabelled.get(&song_id) {
                // A retry that found it AI leaves its failure behind, which the tag outranks.
                _ if found => false,
                Some(&true) if starting => true,
                Some(_) => return false,
                None => false,
            };
            // One lookup a song, which a video standing in for it joins.
            if let Some((_, joined)) = state.ai_label_looking.get_mut(&song_id) {
                if !joined.contains(&entry.id) {
                    joined.push(entry.id.clone());
                }
                return false;
            }
            let mut ids = vec![song_id.clone()];
            if entry.id != song_id {
                ids.push(entry.id.clone());
            }
            if found {
                // A video coming up after its song was found AI goes without asking.
                state.settings.blocked_artists.tag(&ids);
            }
            (song_id, ids, found, retrying)
        };
        if found {
            self.leave_out_found(&ids, false);
            return true;
        }
        if crate::platform::network::offline() {
            return false;
        }
        let api = self.api.clone();
        let (asked, asked_id) = (song_id.clone(), song_id.clone());
        let task_id = Rc::new(Cell::new(None));
        let my_id = Rc::clone(&task_id);
        let handle = self.spawn(
            async move { api.ai_labelled(&asked).await },
            move |app, labelled| {
                let ids = {
                    let state = &mut *app.state.borrow_mut();
                    // An abort misses an answer already waiting its turn.
                    let looking = &mut state.ai_label_looking;
                    let taken = take_matching(looking, &asked_id, my_id.get(), |(h, _)| h);
                    let Some((_, ids)) = taken else {
                        return;
                    };
                    match labelled {
                        // A version picked by hand meanwhile plays whatever it is.
                        Ok(true) if !state.versions.is_picked(&asked_id) => {
                            state.settings.blocked_artists.tag(&ids);
                            ids
                        }
                        Ok(true) => return,
                        Ok(false) => {
                            state.ai_unlabelled.set(asked_id, false);
                            return;
                        }
                        // Kept so it isn't asked on every prefetch; `true` allows one retry.
                        Err(e) => {
                            log::debug!("could not ask whether the song is AI: {e}");
                            state.ai_unlabelled.set(asked_id, !retrying);
                            return;
                        }
                    }
                };
                app.leave_out_found(&ids, false);
            },
        );
        task_id.set(Some(handle.id()));
        (self.state.borrow_mut().ai_label_looking).insert(song_id, (handle, ids));
        false
    }

    /// Cancels in-flight AI tag lookups that are neither the current track nor the next one up.
    pub(in crate::app) fn cancel_stale_ai_tag_lookups(&self) {
        let mut guard = self.state.borrow_mut();
        let state = &mut *guard;
        if state.ai_label_looking.is_empty() {
            return;
        }
        let keep = ai_tag_keep_ids(
            state.queue.current(),
            state.queue.peek_next(),
            &state.versions,
            &state.song_versions,
        );
        state.ai_label_looking.retain(|id, (handle, _)| {
            if keep.contains(id) {
                true
            } else {
                handle.abort();
                false
            }
        });
    }

    /// A song row's entry sparing the artist Block AI music holds it back for.
    pub(in crate::app) fn track_spare_label(&self, section: usize, index: usize) -> SharedString {
        let state = self.state.borrow();
        spare_label(
            &state.settings.blocked_artists,
            row_track(&state, section, index),
        )
    }

    /// The same for a song by ID.
    pub(in crate::app) fn song_spare_label(&self, id: &str) -> SharedString {
        let state = self.state.borrow();
        spare_label(&state.settings.blocked_artists, find_song(&state, id))
    }

    /// Sparing lifts only Block AI music's hold, so its toasts are blocking's.
    pub(in crate::app) fn toggle_spared(self: &Rc<Self>, track: &Track) {
        let found = self
            .state
            .borrow()
            .settings
            .blocked_artists
            .ai_artist(track);
        let Some((artist, was_spared)) = found.map(|(a, spared)| (a.clone(), spared)) else {
            return;
        };
        self.update_settings(|s| {
            s.spared_artists.toggle(artist.clone());
            s.blocked_artists
                .hold_ai(s.block_ai.then_some(&s.spared_artists));
        });
        if was_spared {
            self.toast(tr!("Blocked {}", artist.name));
            self.leave_out_unspared(&[artist].into_iter().collect());
        } else {
            self.toast(tr!("Unblocked {}", artist.name));
        }
    }

    /// Songs by artists in `was` no longer spared, which Block AI music now
    /// holds back, leave the queue; the one playing stays, as the list skips none.
    pub(in crate::app) fn leave_out_unspared(self: &Rc<Self>, was: &Blocked) {
        let unspared: Blocked = {
            let spared = &self.state.borrow().settings.spared_artists;
            (was.artists().iter())
                .filter(|a| !spared.matches(a))
                .cloned()
                .collect()
        };
        if !unspared.artists().is_empty() {
            let held = |t: &Track| self.state.borrow().settings.blocked_artists.has(t);
            self.leave_out(|t| unspared.has(t) && held(t));
        }
    }

    /// Leaves out the AI music list's artists while the setting is on, and
    /// arms its next fetch. `asked`, from the switch, toasts a failure as
    /// the user is waiting; queue purging follows `ai_artists_purge_owed`.
    pub(in crate::app) fn load_ai_artists(self: &Rc<Self>, asked: bool) {
        let held = {
            let settings = &mut self.state.borrow_mut().settings;
            if !settings.block_ai {
                return;
            }
            // From launch too, so YouTube's label counts while the list loads.
            settings
                .blocked_artists
                .hold_ai(Some(&settings.spared_artists));
            settings.blocked_artists.ai_list()
        };
        let load = self.spawn(crate::ai_artists::load(held), move |app, listed| {
            // An abort misses a load already done whose `done` waits its turn.
            if !app.state.borrow().settings.block_ai {
                return;
            }
            let (purge, still_owed) = ai_purge_decision(
                app.ai_artists_purge_owed.get(),
                listed.as_ref().ok().map(|(_, due)| *due),
            );
            app.ai_artists_purge_owed.set(still_owed);
            let again = match listed {
                Ok((listed, due)) => {
                    // First, so Smart Shuffle's top-up after a purge honours it.
                    let spared = {
                        let settings = &mut app.state.borrow_mut().settings;
                        settings.blocked_artists.set_ai_list(listed.clone());
                        purge.then(|| settings.spared_artists.clone())
                    };
                    if let Some(spared) = spared {
                        let mut only = Blocked::default();
                        only.hold_ai(Some(&spared));
                        only.set_ai_list(listed);
                        app.leave_out_of_queue(&only);
                    }
                    app.ai_artists_failures.set(0);
                    due
                }
                Err(e) => {
                    log::warn!("{e}");
                    if asked {
                        app.toast(tr!(
                            "Couldn't get the AI music list. It will be tried again."
                        ));
                    }
                    let failures = app.ai_artists_failures.get();
                    app.ai_artists_failures.set(failures + 1);
                    (AI_ARTISTS_RETRY * 2u32.pow(failures.min(7))).min(crate::ai_artists::FRESH_FOR)
                }
            };
            app.after(&app.ai_artists_timer, again, |app| {
                app.load_ai_artists(false)
            });
        });
        if let Some(old) = self.ai_artists_load.replace(Some(load)) {
            old.abort();
        }
    }

    /// Takes `blocked`'s songs out of the queue, never the current one.
    pub(in crate::app) fn leave_out_of_queue(self: &Rc<Self>, blocked: &Blocked) {
        self.leave_out(|t| blocked.has(t));
    }

    /// Removes every queued track matching `pred`, never the current one.
    pub(super) fn leave_out(self: &Rc<Self>, pred: impl Fn(&Track) -> bool) {
        self.leave_out_with(pred, true);
    }

    /// As `leave_out`, offering the songs back only when `undo`.
    fn leave_out_with(self: &Rc<Self>, pred: impl Fn(&Track) -> bool, undo: bool) {
        let rows = {
            let queue = &self.state.borrow().queue;
            let current = queue.current_index();
            (queue.items().enumerate())
                .filter(|&(i, t)| Some(i) != current && pred(t))
                .map(|(i, _)| i)
                .collect()
        };
        self.queue_remove_with(rows, undo);
    }

    /// A block found late, a dislike or YouTube's AI label, takes `ids` out and skips
    /// the one playing, but never the song picked by hand; `undo` offers them back.
    pub(in crate::app) fn leave_out_found(self: &Rc<Self>, ids: &[String], undo: bool) {
        if ids.contains(&self.state.borrow().playback.picked) {
            return;
        }
        self.leave_out_and_skip(|t| ids.contains(&t.id), undo);
    }

    /// Removes queued tracks matching `matches` and skips the current one if
    /// playing; `undo` offers the removed back.
    pub(super) fn leave_out_and_skip(
        self: &Rc<Self>,
        matches: impl Fn(&Track) -> bool,
        undo: bool,
    ) {
        // First, so the skip lands on a song kept.
        self.leave_out_with(&matches, undo);
        let playing = {
            let queue = &self.state.borrow().queue;
            (queue.current())
                .filter(|t| matches(t))
                .zip(queue.current_uid())
                .map(|(t, uid)| (t.id.clone(), uid))
        };
        let Some((id, uid)) = playing else { return };
        if self.is_paused() || self.stopped() {
            // So its autoplay radio doesn't follow it; a later one leaves it out.
            self.drop_autoplay_radio(&id);
            return;
        }
        self.skip_past(&id);
        // Its entry, skipped past; stopped on it, `prefetch_next` takes it out
        // once the skip carries on.
        let row = self.state.borrow().queue.find_uid(uid);
        self.queue_remove_with(row.into_iter().collect(), undo);
    }

    /// Takes the artist just blocked out of the queue and skips their song
    /// playing, but not one paused, which a skip would play. Only this artist.
    fn leave_out_blocked(self: &Rc<Self>, artist: ArtistRef) {
        let blocked: Blocked = [artist].into_iter().collect();
        self.leave_out_and_skip(|t| blocked.has(t), true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn purges_after_stale_copy_and_again_once_fresh() {
        let (purge, owed) = ai_purge_decision(true, Some(Duration::ZERO));
        assert!(purge);
        assert!(owed);

        let (purge, owed) = ai_purge_decision(owed, Some(crate::ai_artists::FRESH_FOR));
        assert!(purge);
        assert!(!owed);
    }

    #[test]
    fn keeps_purge_owed_past_a_failure_until_success() {
        let (purge, owed) = ai_purge_decision(true, None);
        assert!(!purge);
        assert!(owed);

        let (purge, owed) = ai_purge_decision(owed, Some(crate::ai_artists::FRESH_FOR));
        assert!(purge);
        assert!(!owed);
    }

    #[test]
    fn refresh_without_owed_purge_leaves_queue_alone() {
        assert_eq!(
            ai_purge_decision(false, Some(Duration::ZERO)),
            (false, false)
        );
        assert_eq!(
            ai_purge_decision(false, Some(crate::ai_artists::FRESH_FOR)),
            (false, false)
        );
        assert_eq!(ai_purge_decision(false, None), (false, false));
    }

    #[test]
    fn asks_about_a_song_or_a_videos_song_version_unless_it_plays_whatever() {
        let track = |id: &str, video, artist: &str| Track {
            id: id.into(),
            video,
            artists: vec![ArtistRef {
                id: None,
                name: artist.into(),
            }],
            ..Default::default()
        };
        let (song, video) = (track("s", false, "Artist"), track("v", true, "Artist"));
        let none = Blocked::default();
        let asked = |entry: &Track, known: Option<&Track>, may_swap, spared: &Blocked| {
            ai_label_song(entry, known, may_swap, spared, |id| id == "picked").map(|t| t.id.clone())
        };
        assert_eq!(asked(&song, None, false, &none).as_deref(), Some("s"));
        assert_eq!(
            asked(&video, Some(&song), true, &none).as_deref(),
            Some("s"),
            "a video by the song that would play in its place"
        );
        assert_eq!(
            asked(&video, None, true, &none),
            None,
            "never a video itself"
        );
        assert_eq!(
            asked(&video, Some(&song), false, &none),
            None,
            "a video staying itself"
        );
        let other_video = track("w", true, "Artist");
        assert_eq!(asked(&video, Some(&other_video), true, &none), None);

        let spared: Blocked = [ArtistRef {
            id: None,
            name: "artist".into(),
        }]
        .into_iter()
        .collect();
        assert_eq!(
            asked(&song, None, false, &spared),
            None,
            "a spared artist's"
        );
        let by_other = track("s", false, "Other");
        assert_eq!(
            asked(&video, Some(&by_other), true, &spared),
            None,
            "spared on the video"
        );

        let upload = Track {
            upload: true,
            ..song.clone()
        };
        assert_eq!(asked(&upload, None, false, &none), None, "an upload");
        let picked = track("picked", false, "Artist");
        assert_eq!(asked(&picked, None, false, &none), None, "picked by hand");
        let picked_video = track("picked", true, "Artist");
        assert_eq!(asked(&picked_video, Some(&song), true, &none), None);
        assert_eq!(
            asked(&video, Some(&picked), true, &none),
            None,
            "a version picked"
        );
    }

    #[test]
    fn hidden_card_items_projects_titles_and_subtitles() {
        use crate::api::Card;

        let mut hidden = HiddenListenAgain::default();
        assert!(hidden_card_items(&hidden).is_empty());

        let mut song = Card::bare(CardKind::Song, "v1", "Midnight City");
        song.subtitle = "M83".into();
        let album = Card::bare(CardKind::Album, "MPRE1", "Hurry Up");
        assert!(hidden.hide(&song).is_some());
        assert!(hidden.hide(&album).is_some());

        let items = hidden_card_items(&hidden);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title.as_str(), "Midnight City");
        assert_eq!(items[0].subtitle.as_str(), "M83");
        assert_eq!(items[1].title.as_str(), "Hurry Up");
        assert_eq!(items[1].subtitle.as_str(), "");
    }

    #[test]
    fn ai_tag_keep_ids_preserves_current_next_and_song_versions() {
        let current = Track {
            id: "vid_cur".into(),
            video: true,
            ..Default::default()
        };
        let cur_song = Track {
            id: "song_cur".into(),
            ..Default::default()
        };
        let next = Track {
            id: "vid_next".into(),
            video: true,
            ..Default::default()
        };
        let next_song = Track {
            id: "song_next".into(),
            ..Default::default()
        };
        let mut song_versions = crate::settings::SongVersionsCache::default();
        song_versions.put("vid_cur".into(), Some(cur_song));
        song_versions.put("vid_next".into(), Some(next_song));
        let versions = crate::settings::Versions::default();

        let keep = ai_tag_keep_ids(Some(&current), Some(&next), &versions, &song_versions);
        assert!(keep.contains("vid_cur"));
        assert!(keep.contains("song_cur"));
        assert!(keep.contains("vid_next"));
        assert!(keep.contains("song_next"));
        assert!(!keep.contains("stale_id"));
    }
}
