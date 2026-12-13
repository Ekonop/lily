//! Destructive edits show at once and wait behind their toast's Undo; YouTube
//! hears of one only as the toast goes, another edit comes, or the app quits.

use std::{
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use slint::Timer;
use tokio::task::AbortHandle;

use super::{
    App,
    library::playlist_edit::{Deleted, Removed},
    session::Removal,
};
use crate::{
    api::{self, Api, Rating, Route, Track},
    i18n::tr,
    queue::Taken,
    settings,
};

/// How long quitting, signing in or out, or opening a page waits on YouTube.
pub(super) const WAIT: Duration = Duration::from_secs(3);

/// An edit shown already, held while its toast offers Undo.
pub(super) enum Edit {
    History(Box<Removal>),
    Queue(Taken<Track>),
    Songs(Removed),
    /// `was`, the session's rating before, for putting back; `track` to unlove
    /// on Last.fm once YouTube took it.
    Unlike {
        id: String,
        was: Option<Rating>,
        track: Option<Track>,
    },
    Delete(Deleted),
    HideListenAgain(settings::HiddenCard),
}

/// What YouTube is told, owned so it can go to a worker.
#[derive(Debug, PartialEq)]
enum Request {
    History(String),
    Songs(String, Vec<Track>),
    Unlike(String),
    Delete(String),
}

impl Request {
    /// Flags `sent` on success, for an exit that never hears the answer.
    async fn send(
        self,
        api: Api,
        sent: Arc<AtomicBool>,
        rating_lock: Option<Arc<tokio::sync::Mutex<()>>>,
    ) -> api::Result<()> {
        let result = match self {
            Request::History(token) => api.remove_from_history(&token).await,
            Request::Songs(id, tracks) => api.remove_from_playlist(&id, &tracks).await,
            Request::Unlike(id) => {
                let _guard = match rating_lock {
                    Some(lock) => Some(lock.lock_owned().await),
                    None => None,
                };
                api.rate(&id, Rating::None).await
            }
            Request::Delete(id) => api.delete_playlist(&id).await,
        };
        sent.store(result.is_ok(), Ordering::Release);
        result
    }
}

/// An edit on its way to YouTube, kept until answered or the app quits.
pub(super) struct Sending {
    send: AbortHandle,
    sent: Arc<AtomicBool>,
    /// The account it was made in.
    account: u64,
    edit: Edit,
}

/// Waits, at most `wait`, for `sends` to finish; they carry on past it.
async fn finish(sends: Vec<AbortHandle>, wait: Duration) {
    let finished = async {
        while sends.iter().any(|send| !send.is_finished()) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let _ = tokio::time::timeout(wait, finished).await;
}

impl Edit {
    /// None for an edit YouTube never needs to hear of.
    fn request(&self) -> Option<Request> {
        match self {
            Edit::History(removal) => removal.track.set_video_id.clone().map(Request::History),
            Edit::Queue(_) | Edit::HideListenAgain(_) => None,
            // Cloned, as a refusal puts them back.
            Edit::Songs(removed) => Some(Request::Songs(
                removed.target.id.clone(),
                removed.taken.iter().map(|(_, t)| t.clone()).collect(),
            )),
            Edit::Unlike { id, .. } => Some(Request::Unlike(id.clone())),
            Edit::Delete(deleted) => Some(Request::Delete(deleted.id.clone())),
        }
    }

    /// Whether loading `route` from YouTube would bring back what it took.
    fn touches(&self, route: &Route) -> bool {
        match (self, route) {
            (Edit::History(_), Route::History) => true,
            (Edit::Songs(removed), Route::Playlist(id)) => *id == removed.target.id,
            (Edit::Unlike { .. }, Route::LibrarySongs) => true,
            (Edit::Unlike { .. }, Route::Playlist(id)) => id == "LM",
            (Edit::Delete(_), Route::Library | Route::LibraryPlaylists) => true,
            (Edit::Delete(deleted), Route::Playlist(id)) => *id == deleted.id,
            _ => false,
        }
    }
}

impl App {
    /// Toasts `message` with Undo, holding `edit` until the toast goes.
    pub(super) fn offer_undo(self: &Rc<Self>, message: String, edit: Edit) {
        // First, as it commits the edit before.
        self.toast_with(message, tr!("Undo"));
        *self.undo.borrow_mut() = Some(edit);
    }

    /// Takes the held edit should `held` pick it, leaving it unsent.
    pub(super) fn take_undo_if(&self, held: impl FnOnce(&Edit) -> bool) -> Option<Edit> {
        let mut undo = self.undo.borrow_mut();
        undo.take_if(|edit| held(edit))
    }

    pub(super) fn undo(self: &Rc<Self>) {
        let edit = self.undo.borrow_mut().take();
        if let Some(edit) = edit {
            self.put_back(edit);
        }
    }

    /// Back as it was, with no word to YouTube.
    fn put_back(self: &Rc<Self>, edit: Edit) {
        match edit {
            Edit::History(removal) => self.put_back_play(*removal),
            Edit::Queue(taken) => self.put_back_queue(taken),
            Edit::Songs(removed) => self.put_back_songs(&removed),
            Edit::Unlike { id, was, .. } => self.put_back_like(&id, was),
            Edit::Delete(deleted) => self.put_back_playlist(deleted),
            Edit::HideListenAgain(card) => self.restore_listen_again(&card),
        }
    }

    /// Serialises an unlike with other ratings while Last.fm loves follow them.
    fn rating_lock_for(&self, request: &Request) -> Option<Arc<tokio::sync::Mutex<()>>> {
        (matches!(request, Request::Unlike(_)) && self.state.borrow().settings.lastfm_love)
            .then(|| Arc::clone(&self.rating_lock))
    }

    /// Tells YouTube of the held edit, under the account it was made in.
    pub(super) fn commit_undo(self: &Rc<Self>) {
        // Its renewed cookies, should the account change while this sends.
        let api = {
            let mut api = self.edit_api.borrow_mut();
            *api = api.pinned();
            api.clone()
        };
        let Some(edit) = self.undo.borrow_mut().take() else {
            return;
        };
        self.drop_toast_action();
        if matches!(edit, Edit::Queue(_)) {
            // Smart Shuffle waited on the Undo. A turn later, so an edit
            // offered in its place is held first.
            let weak = Rc::downgrade(self);
            Timer::single_shot(Duration::ZERO, move || {
                if let Some(app) = weak.upgrade() {
                    app.prefetch_next();
                }
            });
        }
        let Some(request) = edit.request() else {
            return self.edit_sent(edit);
        };
        let rating_lock = self.rating_lock_for(&request);
        let sent = Arc::new(AtomicBool::new(false));
        let key = Arc::clone(&sent);
        let send = self.spawn(
            request.send(api, Arc::clone(&sent), rating_lock),
            move |app, result| {
                app.edit_answered(&key, result);
            },
        );
        let account = self.state.borrow().account;
        self.undo_send.borrow_mut().push(Sending {
            send,
            sent,
            account,
            edit,
        });
    }

    /// Commits the held edit, then runs `then` once every edit on its way is
    /// answered or `WAIT` has passed.
    pub(super) fn commit_undo_then(self: &Rc<Self>, then: impl FnOnce(&Rc<Self>) + 'static) {
        self.commit_undo();
        self.after_sends(self.sending(|_| true), then);
    }

    /// Whether YouTube's copy of `route` could bring back what an edit, held
    /// or on its way, took.
    pub(super) fn undo_touches(&self, route: &Route) -> bool {
        self.held_touches(route) || !self.sending(|edit| edit.touches(route)).is_empty()
    }

    fn held_touches(&self, route: &Route) -> bool {
        (self.undo.borrow().as_ref()).is_some_and(|edit| edit.touches(route))
    }

    /// Unfinished sends of the edits `wanted` picks.
    fn sending(&self, wanted: impl Fn(&Edit) -> bool) -> Vec<AbortHandle> {
        (self.undo_send.borrow().iter())
            .filter(|s| !s.send.is_finished() && wanted(&s.edit))
            .map(|s| s.send.clone())
            .collect()
    }

    fn after_sends(
        self: &Rc<Self>,
        sends: Vec<AbortHandle>,
        then: impl FnOnce(&Rc<Self>) + 'static,
    ) {
        if sends.is_empty() {
            return then(self);
        }
        self.spawn(finish(sends, WAIT), move |app, ()| then(app));
    }

    /// Waits on any edit touching `route`, so its page leaves out what they
    /// took; a held edit that doesn't touch it keeps its Undo.
    pub(super) fn commit_undo_for(
        self: &Rc<Self>,
        route: Route,
        then: impl FnOnce(&Rc<Self>, Route) + 'static,
    ) {
        if self.held_touches(&route) {
            self.commit_undo();
        }
        let sends = self.sending(|edit| edit.touches(&route));
        self.after_sends(sends, move |app| then(app, route));
    }

    /// Sends a held edit with the account it was made in, then pins later
    /// ones to the account now stored. Run before `state.account` moves on.
    pub(super) fn undo_with_account(self: &Rc<Self>) {
        self.commit_undo();
        *self.edit_api.borrow_mut() = self.api.pinned();
    }

    /// The held edit sent, and those on their way given up to `wait` before
    /// the runtime stops; their answers never run, so they settle here.
    pub(super) fn commit_undo_on_exit(&self, wait: Duration) {
        let account = self.state.borrow().account;
        let held = self.undo.borrow_mut().take();
        if let Some(edit) = held {
            match edit.request() {
                Some(request) => {
                    let rating_lock = self.rating_lock_for(&request);
                    let sent = Arc::new(AtomicBool::new(false));
                    let api = self.edit_api.borrow().pinned();
                    let task = self
                        .rt
                        .spawn(request.send(api, Arc::clone(&sent), rating_lock));
                    self.undo_send.borrow_mut().push(Sending {
                        send: task.abort_handle(),
                        sent,
                        account,
                        edit,
                    });
                }
                None => self.edit_settled(&edit),
            }
        }
        let sends = self.undo_send.take();
        if sends.is_empty() {
            return;
        }
        self.rt
            .block_on(finish(sends.iter().map(|s| s.send.clone()).collect(), wait));
        // Any cookie their answers renewed.
        self.api.save_session();
        for sending in sends {
            if !sending.sent.load(Ordering::Acquire) {
                let how = if sending.send.is_finished() {
                    "was refused"
                } else {
                    "went unanswered"
                };
                log::warn!("an edit {how} as the app quit");
            } else if sending.account == account {
                self.edit_settled(&sending.edit);
            }
        }
    }

    /// Settles a send YouTube answered, unless the exit already has.
    fn edit_answered(self: &Rc<Self>, sent: &Arc<AtomicBool>, result: api::Result<()>) {
        let sending = {
            let mut sends = self.undo_send.borrow_mut();
            let at = sends.iter().position(|s| Arc::ptr_eq(&s.sent, sent));
            at.map(|at| sends.swap_remove(at))
        };
        let Some(Sending { account, edit, .. }) = sending else {
            return;
        };
        let ours = self.state.borrow().account == account;
        match result {
            Ok(()) if ours => self.edit_sent(edit),
            Err(e) if ours => self.edit_refused(edit, &e),
            other => {
                if let Err(e) = other {
                    log::warn!("an edit failed after the account changed: {e}");
                }
                // Another account's now, so only its playlist is freed for edits.
                if let Edit::Delete(deleted) = &edit {
                    self.playlist_deleted(deleted);
                }
            }
        }
    }

    fn edit_sent(self: &Rc<Self>, edit: Edit) {
        self.edit_settled(&edit);
        match edit {
            Edit::Unlike {
                track: Some(track), ..
            } => self.scrobble_love(&track, false),
            Edit::Delete(deleted) => self.playlist_gone(&deleted),
            _ => {}
        }
    }

    /// What follows once YouTube took the edit, or will never hear of it again.
    fn edit_settled(&self, edit: &Edit) {
        match edit {
            Edit::History(_) | Edit::Queue(_) | Edit::HideListenAgain(_) => {}
            Edit::Songs(_) => {
                self.forget_page(&Route::Library);
                self.forget_page(&Route::LibraryPlaylists);
            }
            Edit::Unlike { .. } => self.ratings_changed(),
            Edit::Delete(deleted) => self.playlist_deleted(deleted),
        }
    }

    /// Refused: put back as Undo would, saying so unless a later edit is held,
    /// as a toast would commit it and lose its Undo.
    fn edit_refused(self: &Rc<Self>, edit: Edit, e: &str) {
        let message = match &edit {
            Edit::History(removal) => tr!(
                "Couldn't remove \u{201c}{}\u{201d} from your history: {}",
                removal.track.title,
                e
            ),
            Edit::Queue(_) | Edit::HideListenAgain(_) => return,
            Edit::Songs(removed) => {
                if removed.dedup {
                    tr!("Couldn't remove the duplicates: {}", e)
                } else {
                    tr!("Couldn't remove the songs: {}", e)
                }
            }
            Edit::Unlike { .. } => tr!("Couldn't rate the song: {}", e),
            Edit::Delete(deleted) => {
                tr!("Couldn't delete \u{201c}{}\u{201d}: {}", deleted.title, e)
            }
        };
        let partly = match &edit {
            Edit::Songs(removed) => removed.partly_sent(),
            _ => None,
        };
        self.put_back(edit);
        if let Some(route) = partly {
            // Earlier batches may have gone through, so reload YouTube's copy.
            self.forget_page(&route);
            if self.state.borrow().route == route {
                self.reload();
            }
        }
        if self.undo.borrow().is_some() {
            log::warn!("{message}");
        } else {
            self.toast(message);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::Queue;

    #[test]
    fn asks_only_what_youtube_must_hear_and_guards_its_pages() {
        let unlike = Edit::Unlike {
            id: "v1".into(),
            was: None,
            track: None,
        };
        assert_eq!(unlike.request(), Some(Request::Unlike("v1".into())));
        assert!(unlike.touches(&Route::Playlist("LM".into())));
        assert!(unlike.touches(&Route::LibrarySongs));
        assert!(!unlike.touches(&Route::Playlist("PL1".into())));

        let mut queue = Queue::<Track>::new();
        queue.set(vec![Track::default(), Track::default()], 0, false);
        let cleared = Edit::Queue(queue.clear_upcoming().unwrap());
        assert_eq!(cleared.request(), None, "the queue is this PC's alone");
        assert!(!cleared.touches(&Route::History));

        let hidden = Edit::HideListenAgain(settings::HiddenCard {
            kind: api::CardKind::Song,
            id: "v1".into(),
            title: "Song".into(),
            subtitle: "Artist".into(),
        });
        assert_eq!(hidden.request(), None);
        assert!(!hidden.touches(&Route::Home));
        assert!(!hidden.touches(&Route::Library));
        assert!(!hidden.touches(&Route::History));
    }
}
