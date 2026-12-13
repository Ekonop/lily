//! Blocking artists from the menus, which leaves their songs out of what
//! plays unless chosen, and unblocking them from Settings; likewise the
//! artists the AI music list names.

use std::{rc::Rc, time::Duration};

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use super::pins::find_card;
use crate::{
    BlockedSongItem, HiddenCardItem, SettingsExtras,
    api::{ArtistRef, CardKind, Route, Track},
    app::{
        App,
        browse::actions::{card_kind, find_song},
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
                s.blocked_artists.set_listed(None);
            }
        });
        self.ai_artists_failures.set(0);
        self.ai_artists_purge_owed.set(on);
        if on {
            self.load_ai_artists(true);
        } else {
            self.ai_artists_timer.stop();
            if let Some(load) = self.ai_artists_load.take() {
                load.abort();
            }
        }
    }

    /// Leaves out the AI music list's artists while the setting is on, and
    /// arms its next fetch. `asked`, from the switch, toasts a failure as
    /// the user is waiting; queue purging follows `ai_artists_purge_owed`.
    pub(in crate::app) fn load_ai_artists(self: &Rc<Self>, asked: bool) {
        let held = {
            let settings = &self.state.borrow().settings;
            if !settings.block_ai {
                return;
            }
            settings.blocked_artists.listed()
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
                    (app.state.borrow_mut().settings.blocked_artists)
                        .set_listed(Some(listed.clone()));
                    if purge {
                        let mut only = Blocked::default();
                        only.set_listed(Some(listed));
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
        let rows = {
            let queue = &self.state.borrow().queue;
            let current = queue.current_index();
            (queue.items().enumerate())
                .filter(|&(i, t)| Some(i) != current && pred(t))
                .map(|(i, _)| i)
                .collect()
        };
        self.queue_remove(rows);
    }

    /// Removes queued tracks matching `matches` and skips the current one if playing.
    pub(super) fn leave_out_and_skip(self: &Rc<Self>, matches: impl Fn(&Track) -> bool) {
        // First, so the skip lands on a song kept.
        self.leave_out(&matches);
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
        self.queue_remove(row.into_iter().collect());
    }

    /// Takes the artist just blocked out of the queue and skips their song
    /// playing, but not one paused, which a skip would play. Only this artist.
    fn leave_out_blocked(self: &Rc<Self>, artist: ArtistRef) {
        let blocked: Blocked = [artist].into_iter().collect();
        self.leave_out_and_skip(|t| blocked.has(t));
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
}
