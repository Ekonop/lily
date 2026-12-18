//! Signed-out on-device playlists and saved albums, plus migrating a local
//! playlist up to YouTube Music once signed in.

use std::{collections::HashSet, rc::Rc};

use crate::app::App;
use crate::{
    api::{
        self, Api, CARD_THUMB, Card, CardKind, CardLayout, Header, Page, QueueMode, Route, Section,
        Track,
    },
    i18n::{tr, trn},
    settings::{self, LocalLibrary, LocalPlaylist},
};

/// Saves `library` atomically to `locals.json` off the UI thread in ticket order.
pub(in crate::app) fn save_in_background(rt: &tokio::runtime::Handle, library: &LocalLibrary) {
    let ticket = settings::LOCAL_LIBRARY_SAVES.ticket();
    let copy = library.clone();
    rt.spawn_blocking(move || {
        copy.save(ticket);
    });
}

/// Albums and playlists save locally signed out; uploads don't, as they only play signed in.
pub(in crate::app) fn can_save_locally(card: &Card) -> bool {
    matches!(card.kind, CardKind::Album | CardKind::Playlist) && !api::is_upload_page(&card.id)
}

/// A local playlist represented as a grid card for signed-out Library.
pub(in crate::app) fn local_playlist_card(playlist: &LocalPlaylist) -> Card {
    Card {
        kind: CardKind::Playlist,
        id: playlist.id.clone(),
        title: playlist.title.clone(),
        subtitle: api::songs(playlist.tracks.len() as u64),
        thumb: playlist
            .tracks
            .first()
            .and_then(|t| t.thumb.as_deref())
            .map(|url| api::resize_thumb(url, CARD_THUMB)),
        track: None,
    }
}

/// Builds the page for `Route::LocalPlaylist(id)`, or `None` if no such local playlist exists.
pub(in crate::app) fn local_playlist_page(library: &LocalLibrary, id: &str) -> Option<Page> {
    let playlist = library.playlist(id)?;
    let count = playlist.tracks.len() as u64;
    let header = Header {
        label: tr!("Playlist").to_owned(),
        title: playlist.title.clone(),
        subtitle: tr!("On this PC").to_owned(),
        meta: api::playlist_meta(Some(count), &playlist.tracks, true),
        thumb: playlist.tracks.first().and_then(Track::large_thumb),
        count: Some(count),
        ..Default::default()
    };
    let sections = if playlist.tracks.is_empty() {
        Vec::new()
    } else {
        vec![Section::Tracks {
            title: String::new(),
            tracks: playlist.tracks.clone(),
            mode: QueueMode::Section,
            numbered: false,
        }]
    };
    Some(Page {
        header: Some(header),
        sections,
        ..Default::default()
    })
}

/// Builds `"Playlists on this PC"` and `"Saved on this PC"` sections for signed-out Library.
pub(in crate::app) fn local_library_sections(library: &LocalLibrary) -> Vec<Section> {
    let mut sections = Vec::with_capacity(2);
    if !library.playlists().is_empty() {
        let cards = library
            .playlists()
            .iter()
            .map(local_playlist_card)
            .collect();
        sections.push(Section::Cards {
            title: tr!("Playlists on this PC").to_owned(),
            cards,
            layout: CardLayout::Grid,
        });
    }
    if !library.saved().is_empty() {
        sections.push(Section::Cards {
            title: tr!("Saved on this PC").to_owned(),
            cards: library.saved().to_vec(),
            layout: CardLayout::Grid,
        });
    }
    sections
}

/// Signed-out Library page backed by `library`, or `None` when nothing is saved on this PC yet.
pub(in crate::app) fn local_library_page(library: &LocalLibrary) -> Option<Page> {
    let sections = local_library_sections(library);
    (!sections.is_empty()).then(|| Page {
        sections,
        ..Default::default()
    })
}

/// Creates a local playlist, rejecting blank titles cleanly.
pub(in crate::app) fn create_playlist(
    library: &mut LocalLibrary,
    title: &str,
    tracks: Vec<Track>,
) -> Result<String, String> {
    library
        .create(title, tracks)
        .ok_or_else(|| tr!("A playlist needs a name").to_owned())
}

/// Deletes a local playlist, returning its title if it existed.
fn delete_playlist(library: &mut LocalLibrary, id: &str) -> Option<String> {
    let title = library.playlist(id)?.title.clone();
    library.delete(id).then_some(title)
}

/// Saves or unsaves an album/playlist card locally, returning whether it is now saved.
pub(in crate::app) fn toggle_saved_card(
    library: &mut LocalLibrary,
    card: Card,
) -> Result<bool, String> {
    if !can_save_locally(&card) {
        return Err(tr!("Can't save this on this PC").to_owned());
    }
    Ok(library.toggle_saved(card))
}

/// Result of migrating a local playlist up to YouTube Music.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::app) struct MigratedPlaylist {
    pub card: Card,
    pub saved: usize,
    pub skipped_local: usize,
    pub failed: Option<String>,
}

/// Deduplicated YouTube video IDs from `playlist` in order, plus how many local files were skipped.
pub(in crate::app) fn migration_video_ids(playlist: &LocalPlaylist) -> (Vec<String>, usize) {
    let mut seen = HashSet::with_capacity(playlist.tracks.len());
    let mut ids = Vec::with_capacity(playlist.tracks.len());
    let mut skipped_local = 0;
    for track in &playlist.tracks {
        if api::is_video_id(&track.id) {
            if seen.insert(track.id.as_str()) {
                ids.push(track.id.clone());
            }
        } else {
            skipped_local += 1;
        }
    }
    (ids, skipped_local)
}

/// The card a playlist just made on YouTube shows in Library until it's listed there.
pub(super) fn created_playlist_card(
    id: String,
    title: String,
    songs: usize,
    thumb: Option<String>,
) -> Card {
    Card {
        kind: CardKind::Playlist,
        id,
        title,
        subtitle: tr!("Playlist \u{2022} {}", api::songs(songs as u64)),
        thumb,
        track: None,
    }
}

/// A YouTube playlist card's art, from the first of `tracks` that's on YouTube.
pub(super) fn card_thumb(tracks: &[Track]) -> Option<String> {
    tracks
        .iter()
        .find(|t| api::is_video_id(&t.id))
        .and_then(|t| t.thumb.as_deref())
        .map(|url| api::resize_thumb(url, CARD_THUMB))
}

fn build_migrated_playlist(
    playlist: &LocalPlaylist,
    id: String,
    saved: usize,
    skipped_local: usize,
    failed: Option<String>,
) -> MigratedPlaylist {
    let thumb = card_thumb(&playlist.tracks);
    MigratedPlaylist {
        card: created_playlist_card(id, playlist.title.trim().to_owned(), saved, thumb),
        saved,
        skipped_local,
        failed,
    }
}

/// Creates a private YouTube Music playlist containing every YouTube song in `playlist`.
pub(in crate::app) async fn migrate_local_playlist_to_youtube(
    api: &Api,
    playlist: &LocalPlaylist,
) -> api::Result<MigratedPlaylist> {
    let title = playlist.title.trim();
    if title.is_empty() {
        return Err(tr!("A playlist needs a name").to_owned());
    }
    let (ids, skipped_local) = migration_video_ids(playlist);
    if !playlist.tracks.is_empty() && ids.is_empty() {
        return Err(tr!("No YouTube songs in this playlist").to_owned());
    }
    let created = api.create_playlist(title, &ids).await?;
    Ok(build_migrated_playlist(
        playlist,
        created.id,
        created.saved,
        skipped_local,
        created.failed,
    ))
}

impl App {
    /// Applies `edit` to `state.local_library` and writes `locals.json` off-thread when changed.
    pub(super) fn edit_local_library<R>(
        &self,
        edit: impl FnOnce(&mut LocalLibrary) -> (R, bool),
    ) -> R {
        let (result, snapshot) = {
            let mut state = self.state.borrow_mut();
            let (result, changed) = edit(&mut state.local_library);
            (result, changed.then(|| state.local_library.clone()))
        };
        if let Some(copy) = snapshot {
            save_in_background(&self.rt, &copy);
        }
        result
    }

    /// Displays `Route::LocalPlaylist(id)` from the local library.
    pub(in crate::app) fn show_local_playlist(self: &Rc<Self>, id: &str) {
        let page = local_playlist_page(&self.state.borrow().local_library, id);
        self.show_or_empty(page, tr!("This playlist isn't on this PC."));
    }

    /// Re-renders the open local playlist, sidebar or Library after a local edit.
    pub(super) fn refresh_local_view(self: &Rc<Self>, playlist_id: Option<&str>) {
        let (route, signed_in) = {
            let state = self.state.borrow();
            (state.route.clone(), state.signed_in)
        };
        match route {
            Route::LocalPlaylist(ref id) => {
                self.list_library();
                if playlist_id.is_none_or(|p| p == id) {
                    self.prepare_reshow();
                    self.show_local_playlist(id);
                }
            }
            Route::Library if !signed_in => {
                self.list_library();
                let page = local_library_page(&self.state.borrow().local_library);
                self.prepare_reshow();
                self.show_or_empty(
                    page,
                    tr!("Sign in to see your playlists, albums and artists."),
                );
            }
            _ => self.refresh_library_view(),
        }
    }

    /// Creates a new local playlist on this PC and returns its ID on success.
    pub(in crate::app) fn create_local_playlist(
        self: &Rc<Self>,
        title: String,
        tracks: Vec<Track>,
    ) -> Option<String> {
        let created = self.edit_local_library(|lib| match create_playlist(lib, &title, tracks) {
            Ok(id) => (Ok(id), true),
            Err(e) => (Err(e), false),
        });
        match created {
            Ok(id) => {
                self.refresh_local_view(None);
                Some(id)
            }
            Err(e) => {
                self.toast(e);
                None
            }
        }
    }

    /// Renames a local playlist on this PC and refreshes its page if open.
    pub(in crate::app) fn rename_local_playlist(self: &Rc<Self>, id: String, title: String) {
        let changed = self.edit_local_library(|lib| {
            let changed = lib.rename(&id, &title);
            (changed, changed)
        });
        if changed {
            self.refresh_local_view(Some(&id));
        }
    }

    /// Deletes a local playlist from this PC, leaving its page if open.
    pub(in crate::app) fn delete_local_playlist(self: &Rc<Self>, id: String) {
        let deleted = self.edit_local_library(|lib| {
            let title = delete_playlist(lib, &id);
            let changed = title.is_some();
            (title, changed)
        });
        if let Some(title) = deleted {
            let route = Route::LocalPlaylist(id);
            let was_open = self.state.borrow().route == route;
            self.toast(tr!("Deleted \u{201c}{}\u{201d}", title));
            self.leave_deleted(route);
            if was_open {
                self.list_library();
            } else {
                self.refresh_local_view(None);
            }
        }
    }

    /// Removes tracks by ID from a local playlist on this PC.
    pub(in crate::app) fn remove_from_local_playlist(
        self: &Rc<Self>,
        id: String,
        track_ids: Vec<String>,
    ) -> bool {
        let changed = self.edit_local_library(|lib| {
            let changed = lib.remove(&id, &track_ids);
            (changed, changed)
        });
        if changed {
            self.refresh_local_view(Some(&id));
        }
        changed
    }

    /// Toggles saving an album or playlist locally while signed out; returns its new saved state.
    pub(in crate::app) fn toggle_saved_locally(self: &Rc<Self>, card: Card) -> Option<bool> {
        let result = self.edit_local_library(|lib| match toggle_saved_card(lib, card) {
            Ok(saved) => (Ok(saved), true),
            Err(e) => (Err(e), false),
        });
        match result {
            Ok(saved) => {
                self.toast(if saved {
                    tr!("Saved to your library")
                } else {
                    tr!("Removed from your library")
                });
                self.refresh_local_view(None);
                Some(saved)
            }
            Err(e) => {
                self.toast(e);
                None
            }
        }
    }

    /// Looks up a local playlist by ID and copies it to YouTube Music.
    pub(in crate::app) fn save_local_playlist_by_id(self: &Rc<Self>, id: &str) {
        let playlist = self.state.borrow().local_library.playlist(id).cloned();
        if let Some(playlist) = playlist {
            self.save_local_playlist_to_youtube(playlist);
        }
    }

    /// Copies a local playlist to the signed-in YouTube account, leaving the PC copy intact.
    pub(in crate::app) fn save_local_playlist_to_youtube(self: &Rc<Self>, playlist: LocalPlaylist) {
        let account = {
            let state = self.state.borrow();
            if !state.signed_in {
                drop(state);
                self.toast(tr!("Sign in to save to YouTube"));
                return;
            }
            state.account
        };
        let api = self.edit_api.borrow().pinned();
        let title = playlist.title.clone();
        self.spawn(
            async move { migrate_local_playlist_to_youtube(&api, &playlist).await },
            move |app, result| match result {
                Ok(migrated) => {
                    app.toast(match &migrated.failed {
                        None if migrated.skipped_local > 0 => trn!(
                            "Saved as \u{201c}{}\u{201d} ({n} local file skipped)",
                            "Saved as \u{201c}{}\u{201d} ({n} local files skipped)",
                            migrated.skipped_local as u64,
                            title
                        ),
                        None => tr!("Saved as \u{201c}{}\u{201d}", title),
                        Some(e) => trn!(
                            "Saved only the first {n} song to \u{201c}{}\u{201d}: {}",
                            "Saved only the first {n} songs to \u{201c}{}\u{201d}: {}",
                            migrated.saved as u64,
                            title,
                            e
                        ),
                    });
                    if app.state.borrow().account == account {
                        app.add_created_playlist_card(migrated.card);
                    }
                }
                Err(e) => app.toast(tr!("Couldn't save the playlist: {}", e)),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::UPLOADED_ALBUM;

    fn song(id: &str, secs: u32) -> Track {
        Track {
            id: id.into(),
            title: format!("Song {id}"),
            duration: Some(secs),
            thumb: Some("https://lh3.googleusercontent.com/art=w120-h120-l80-rj".into()),
            ..Default::default()
        }
    }

    #[test]
    fn builds_local_playlist_and_signed_out_library_pages() {
        let mut lib = LocalLibrary::default();
        assert!(local_library_page(&lib).is_none());
        assert!(local_playlist_page(&lib, "missing").is_none());

        let empty_id = create_playlist(&mut lib, "Empty Mix", Vec::new()).unwrap();
        let empty_page = local_playlist_page(&lib, &empty_id).unwrap();
        let header = empty_page.header.as_ref().unwrap();
        assert_eq!(header.title, "Empty Mix");
        assert_eq!(header.subtitle, "On this PC");
        assert_eq!(header.meta, "0 songs");
        assert!(empty_page.sections.is_empty());

        let id = create_playlist(
            &mut lib,
            "Late Night",
            vec![song("aaaaaaaaaaa", 180), song("bbbbbbbbbbb", 240)],
        )
        .unwrap();
        let page = local_playlist_page(&lib, &id).unwrap();
        let header = page.header.as_ref().unwrap();
        assert_eq!(header.title, "Late Night");
        assert_eq!(header.meta, "2 songs • 7 min");
        assert!(header.thumb.as_deref().unwrap().contains("w544-h544"));
        assert_eq!(page.header_tracks().len(), 2);

        let album = Card::bare(CardKind::Album, "MPREb_album1", "Currents");
        assert_eq!(toggle_saved_card(&mut lib, album.clone()), Ok(true));
        let sections = local_library_sections(&lib);
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].title(), "Playlists on this PC");
        assert_eq!(sections[0].cards().len(), 2);
        assert_eq!(sections[0].cards()[0].title, "Late Night");
        assert_eq!(sections[0].cards()[0].subtitle, "2 songs");
        assert_eq!(sections[1].title(), "Saved on this PC");
        assert_eq!(sections[1].cards(), &[album]);
        assert!(local_library_page(&lib).is_some());
    }

    #[test]
    fn crud_helpers_validate_names_and_reject_unsavable_cards() {
        let mut lib = LocalLibrary::default();
        assert!(create_playlist(&mut lib, "   ", Vec::new()).is_err());

        let id = create_playlist(&mut lib, "Road Trip", vec![song("aaaaaaaaaaa", 120)]).unwrap();
        assert_eq!(delete_playlist(&mut lib, &id), Some("Road Trip".into()));
        assert_eq!(delete_playlist(&mut lib, &id), None);

        let upload = Card::bare(CardKind::Album, format!("{UPLOADED_ALBUM}b_po_1"), "Upload");
        let artist = Card::bare(CardKind::Artist, "UC123", "Band");
        let playlist = Card::bare(CardKind::Playlist, "PL123", "Mix");
        assert!(!can_save_locally(&upload));
        assert!(!can_save_locally(&artist));
        assert!(can_save_locally(&playlist));
        assert!(toggle_saved_card(&mut lib, upload).is_err());
        assert_eq!(toggle_saved_card(&mut lib, playlist.clone()), Ok(true));
        assert_eq!(toggle_saved_card(&mut lib, playlist), Ok(false));
    }

    #[test]
    fn migration_helpers_filter_local_files_and_reject_invalid_playlists() {
        let local_track = Track {
            id: r"C:\Music\track.flac".into(),
            title: "Local".into(),
            ..Default::default()
        };
        let playlist = LocalPlaylist {
            id: "local-1".into(),
            title: "  Road Trip  ".into(),
            tracks: vec![
                local_track.clone(),
                song("dQw4w9WgXcQ", 213),
                song("kJQP7kiw5Fk", 280),
                song("dQw4w9WgXcQ", 213),
            ],
        };
        let (ids, skipped) = migration_video_ids(&playlist);
        assert_eq!(ids, ["dQw4w9WgXcQ", "kJQP7kiw5Fk"]);
        assert_eq!(skipped, 1);

        let migrated = build_migrated_playlist(&playlist, "PLnew".into(), 2, skipped, None);
        assert_eq!(migrated.card.id, "PLnew");
        assert_eq!(migrated.card.title, "Road Trip");
        assert_eq!(migrated.card.subtitle, "Playlist • 2 songs");
        assert!(
            migrated
                .card
                .thumb
                .as_deref()
                .unwrap()
                .contains("w240-h240")
        );
        assert_eq!(migrated.skipped_local, 1);

        // Async migration fails cleanly on blank titles, local-only lists, or signed-out Api.
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let dir = std::env::temp_dir().join(format!("lily-local-lib-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let api = Api::in_dir(&dir, None);
        let blank = LocalPlaylist {
            id: "local-2".into(),
            title: "   ".into(),
            tracks: Vec::new(),
        };
        assert!(
            rt.block_on(migrate_local_playlist_to_youtube(&api, &blank))
                .is_err()
        );

        let local_only = LocalPlaylist {
            id: "local-3".into(),
            title: "PC Only".into(),
            tracks: vec![local_track],
        };
        let err = rt
            .block_on(migrate_local_playlist_to_youtube(&api, &local_only))
            .unwrap_err();
        assert_eq!(err, "No YouTube songs in this playlist");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
