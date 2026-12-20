//! Dialog controllers for song credits, other versions, local file matching,
//! playlist folders, new playlists, page descriptions and duplicate removal.

use std::{collections::HashSet, rc::Rc};

use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, VecModel};
use tokio::task::AbortHandle;

use super::{
    App, State,
    browse::row_search::{RowQuery, filter_indices, next_gen},
    playback::{AudioSource, PlayingDetails},
    preferences, s,
};
use crate::{
    AboutTextState, AppWindow, ConfirmDedupState, CreditEntry, CreditsDialogState, FolderChoice,
    FolderDialogState, LocalMatchChoice, LocalMatchState, LyricsSearchChoice, LyricsSearchState,
    StatRow, StatsDialogState, VersionChoice, VersionsDialogState,
    api::{
        self, Card, CardKind, Credit, Page, Route, SearchKind, Section, Track,
        lyrics::search::SearchResult,
    },
    audio::{Crossfeed, Reverb},
    i18n::{self, tr, trn},
    images,
    settings::{
        self, Settings,
        local_matches::{ManualMatch, MatchOverride},
    },
};

/// Cap on search candidates shown in the local-match dialog.
const MAX_MATCH_RESULTS: usize = 25;

/// Active mode and target for the shared folder / naming dialog.
enum FolderTarget {
    PickFolder(Card),
    FillFolder(String),
    NewPlaylist,
    NewFolder(Option<Card>),
    RenameFolder(String),
}

/// What the song picker matches: a file on this PC, or a row of an import.
#[derive(Clone)]
pub(in crate::app) enum MatchFor {
    File(String),
    Import {
        history: bool,
        generation: u64,
        row: usize,
    },
}

/// The picker's note of a song already matched, naming its artist if known.
pub(in crate::app) fn matched_label(title: &str, artist: &str) -> String {
    if artist.is_empty() {
        tr!("Matched to {}", title)
    } else {
        tr!("Matched to {} \u{2014} {}", title, artist)
    }
}

/// Unfiltered row kept while the folder dialog's search box filters visible entries.
struct FolderItem {
    id: String,
    name: String,
    subtitle: String,
    checked: bool,
    card: Option<Card>,
}

impl FolderItem {
    fn to_choice(&self) -> FolderChoice {
        FolderChoice {
            id: s(&self.id),
            name: s(&self.name),
            subtitle: s(&self.subtitle),
            checked: self.checked,
        }
    }
}

#[derive(Default)]
pub(super) struct Dialogs {
    credits_gen: u64,
    versions_gen: u64,
    versions_track: Option<Track>,
    versions_list: Vec<Track>,
    local_match_gen: u64,
    local_match_for: Option<MatchFor>,
    local_match_results: Vec<Track>,
    folder_session_gen: u64,
    folder_mode_target: Option<FolderTarget>,
    folder_all_items: Vec<FolderItem>,
    folder_keys: Vec<String>,
    folder_filtered_indices: Vec<usize>,
    lyrics_search_gen: u64,
    lyrics_search_task: Option<AbortHandle>,
    lyrics_search_track_id: Option<String>,
    lyrics_search_results: Vec<SearchResult>,
    /// Settings rows' search keys, kept while Settings is open.
    pub(super) settings_keys: Option<Rc<[String]>>,
}

impl Dialogs {
    /// Drops the folder list and its capacity, and anything still on its way for it.
    fn clear_folder_items(&mut self) {
        self.folder_session_gen = self.folder_session_gen.wrapping_add(1);
        self.folder_all_items = Vec::new();
        self.folder_keys = Vec::new();
        self.folder_filtered_indices = Vec::new();
    }
}

/// Formats YouTube's grouped credit sections for `CreditsDialog`.
fn format_credits(credits: &[Credit]) -> Vec<CreditEntry> {
    credits
        .iter()
        .map(|credit| CreditEntry {
            role: s(&credit.role),
            names: s(credit.names.join(", ")),
        })
        .collect()
}

/// Builds the deduplicated candidate list for "Other versions", keeping `original` and `active`.
fn build_version_candidates(original: &Track, active: &Track, found: Vec<Track>) -> Vec<Track> {
    let has_override = active.id != original.id;
    if found.is_empty() && !has_override {
        return Vec::new();
    }
    let mut seen = HashSet::with_capacity(found.len() + 2);
    let mut list = Vec::with_capacity(found.len() + 2);
    seen.insert(original.id.clone());
    list.push(original.clone());
    for track in found {
        if api::is_video_id(&track.id) && seen.insert(track.id.clone()) {
            list.push(track);
        }
    }
    if has_override && seen.insert(active.id.clone()) {
        list.insert(1, active.clone());
    }
    list
}

/// Extracts unique YouTube songs from a search page, capped for dialog responsiveness.
fn extract_search_songs(page: Page) -> Vec<Track> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for section in page.sections {
        let Section::Tracks { tracks, .. } = section else {
            continue;
        };
        for track in tracks {
            if api::is_video_id(&track.id) && seen.insert(track.id.clone()) {
                out.push(track);
                if out.len() >= MAX_MATCH_RESULTS {
                    return out;
                }
            }
        }
    }
    out
}

// on separate lines, so a word never runs from the name into the subtitle
fn folder_item_text(item: &FolderItem) -> String {
    if item.subtitle.is_empty() {
        item.name.clone()
    } else {
        format!("{}\n{}", item.name, item.subtitle)
    }
}

/// Collects every known YouTube playlist eligible for a folder, excluding Liked music.
fn collect_folder_playlists(state: &State, folder_id: &str) -> Vec<FolderItem> {
    let mut seen = HashSet::new();
    let mut items = Vec::new();
    let mut push_card = |card: &Card| {
        if card.kind != CardKind::Playlist || card.id.is_empty() || card.id == "LM" {
            return;
        }
        if !seen.insert(card.id.clone()) {
            return;
        }
        let owner = state.settings.folder_of(card.kind, &card.id);
        let checked = owner.is_some_and(|f| f.id == folder_id);
        let subtitle = match owner {
            Some(f) if f.id != folder_id => tr!("In \u{201c}{}\u{201d}", f.name),
            _ => card.subtitle.clone(),
        };
        items.push(FolderItem {
            id: card.id.clone(),
            name: card.title.clone(),
            subtitle,
            checked,
            card: Some(card.clone()),
        });
    };

    for card in &state.library {
        push_card(card);
    }
    if matches!(state.route, Route::Library | Route::LibraryPlaylists) {
        for card in state.page.sections.iter().flat_map(Section::cards) {
            push_card(card);
        }
    }
    for route in [Route::LibraryPlaylists, Route::Library] {
        if let Some((page, _)) = state.page_cache.get(&route) {
            for card in page.sections.iter().flat_map(Section::cards) {
                push_card(card);
            }
        }
    }
    for folder in &state.settings.folders {
        for card in &folder.playlists {
            push_card(card);
        }
    }
    items
}

fn track_heading(track: &Track) -> String {
    let artists = track.artist_names();
    if artists.is_empty() {
        track.title.clone()
    } else {
        format!("{} \u{2014} {artists}", track.title)
    }
}

fn format_khz(rate: u32) -> String {
    let tenths = (u64::from(rate) + 50) / 100;
    let text = if tenths.is_multiple_of(10) {
        (tenths / 10).to_string()
    } else {
        i18n::decimal(format!("{}.{}", tenths / 10, tenths % 10))
    };
    tr!("{} kHz", text)
}

fn format_signed_db(db: f64) -> String {
    let tenths = (db * 10.0).round() as i64;
    if tenths == 0 {
        return tr!("{} dB", i18n::decimal("0.0".to_owned()));
    }
    let abs = tenths.unsigned_abs();
    let num = i18n::decimal(format!("{}.{}", abs / 10, abs % 10));
    if tenths > 0 {
        tr!("+{} dB", num)
    } else {
        tr!("{} dB", format!("-{num}"))
    }
}

fn stereo_summary(settings: &Settings) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(3);
    if settings.crossfeed != Crossfeed::Off {
        parts.push(tr!("Crossfeed").to_owned());
    }
    if settings.mono {
        parts.push(tr!("Mono").to_owned());
    }
    let balance = settings.balance.clamp(-1.0, 1.0);
    let pct = (balance.abs() * 100.0).round() as u32;
    if pct > 0 {
        parts.push(if balance < 0.0 {
            tr!("Left {}%", pct)
        } else {
            tr!("Right {}%", pct)
        });
    }
    if parts.is_empty() {
        tr!("Off").to_owned()
    } else {
        parts.join(", ")
    }
}

/// Stats for nerds, without the local effects while casting, as the Cast device skips them.
fn build_stats_rows(
    details: Option<&PlayingDetails>,
    speed: f32,
    settings: &Settings,
    headphones: &str,
    output: Option<&str>,
    casting: bool,
) -> Vec<StatRow> {
    let mut rows = Vec::with_capacity(19);
    let mut push = |name: &str, value: &str| {
        if !value.trim().is_empty() {
            rows.push(StatRow {
                name: s(name),
                value: s(value),
            });
        }
    };
    let format = details.and_then(|d| d.format);
    if let Some(details) = details {
        push(tr!("Codec"), &details.codec.to_uppercase());
        let kbps = if details.bitrate_kbps.is_finite() && details.bitrate_kbps > 0.0 {
            details.bitrate_kbps.round() as u64
        } else {
            0
        };
        if kbps > 0 {
            push(tr!("Bitrate"), &tr!("{} kbps", kbps));
        }
    }
    if let Some(format) = format {
        if format.sample_rate > 0 {
            push(tr!("Sample rate"), &format_khz(format.sample_rate));
        }
        if let Some(bits) = format.bit_depth.filter(|&b| b > 0) {
            push(tr!("Bit depth"), &tr!("{}-bit", bits));
        }
        if format.channels > 0 {
            let channels = if format.channels == 1 {
                tr!("Mono")
            } else {
                tr!("Stereo")
            };
            push(tr!("Channels"), channels);
        }
    }
    if let Some(details) = details {
        // keep YouTube's format identifier untranslated
        if details.itag > 0 {
            push("itag", &details.itag.to_string());
        }
        let size = if details.size > 0 {
            details.size
        } else {
            format.map_or(0, |f| f.file_size)
        };
        if size > 0 {
            push(tr!("File size"), &preferences::file_size_text(size));
        }
        if let Some(client) = details.serving_client {
            push(tr!("Client"), client);
        }
        push(
            tr!("Premium"),
            if details.premium {
                tr!("Yes")
            } else {
                tr!("No")
            },
        );
    }
    if let Some(source) = details.and_then(|d| d.source) {
        let label = match source {
            AudioSource::Streaming => tr!("Streaming"),
            AudioSource::CachedCopy => tr!("Cached copy"),
            AudioSource::Download => tr!("Downloaded"),
            AudioSource::YourFile => tr!("Your file"),
        };
        push(tr!("Source"), label);
    }
    if let Some(db) = details
        .and_then(|d| d.loudness_db)
        .filter(|db| db.is_finite())
    {
        push(tr!("Loudness"), &format_signed_db(f64::from(db)));
    }
    if !casting && let Some(format) = format {
        match format.gain {
            Some(g) if g.is_finite() && g > 0.0 => {
                push(
                    tr!("Normalisation"),
                    &format_signed_db(20.0 * f64::from(g).log10()),
                );
            }
            Some(_) => {}
            None => push(tr!("Normalisation"), tr!("Off")),
        }
    }
    if !casting {
        push(
            tr!("Speed"),
            &format!("{}\u{00d7}", i18n::decimal(speed.to_string())),
        );
        push(tr!("Equaliser"), &preferences::equaliser_summary(settings));
        push(tr!("Headphone correction"), headphones);
        push(tr!("Stereo"), &stereo_summary(settings));
        let reverb = match settings.reverb {
            Reverb::Off => tr!("Off"),
            Reverb::Room => tr!("Room"),
            Reverb::Hall => tr!("Hall"),
            Reverb::Cathedral => tr!("Cathedral"),
        };
        push(tr!("Reverb"), reverb);
    }
    if let Some(name) = output {
        push(tr!("Output"), name);
    }
    if !casting && let Some(rate) = format.and_then(|f| f.output_rate).filter(|&r| r > 0) {
        push(tr!("Output sample rate"), &format_khz(rate));
    }
    rows
}

fn format_stats_text(rows: impl IntoIterator<Item = StatRow>) -> String {
    let mut out = String::new();
    for row in rows {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(row.name.as_str());
        out.push_str(": ");
        out.push_str(row.value.as_str());
    }
    out
}

fn format_search_detail(result: &SearchResult) -> String {
    let source = result.source.name();
    let kind = if result.lyrics.is_synced() {
        tr!("Synced")
    } else {
        tr!("Plain")
    };
    match result.duration.filter(|&secs| secs > 0) {
        Some(secs) => format!(
            "{source} \u{00b7} {kind} \u{00b7} {}",
            api::format_duration(secs)
        ),
        None => format!("{source} \u{00b7} {kind}"),
    }
}

impl App {
    /// Loads uncached row thumbnails asynchronously while `alive` still holds.
    fn load_track_thumbs(
        self: &Rc<Self>,
        tracks: &[Track],
        alive: impl Fn(&Dialogs) -> bool + Copy + 'static,
        apply: impl Fn(&AppWindow, usize, Image) + Copy + 'static,
    ) {
        for (index, track) in tracks.iter().enumerate() {
            let Some(url) = track.thumb.as_deref() else {
                continue;
            };
            if images::cached(url, images::ROW).is_some() {
                continue;
            }
            let url = Some(url.to_owned());
            self.load_image_while(
                url,
                images::ROW,
                move |app| alive(&app.dialogs.borrow()),
                move |app, image| {
                    if alive(&app.dialogs.borrow()) {
                        apply(&app.ui(), index, image);
                    }
                },
            );
        }
    }

    // -- Song credits --------------------------------------------------------

    pub(in crate::app) fn open_credits(self: &Rc<Self>, track: Track) {
        if !api::is_video_id(&track.id) {
            return;
        }
        let generation = {
            let mut dialogs = self.dialogs.borrow_mut();
            dialogs.credits_gen = dialogs.credits_gen.wrapping_add(1);
            dialogs.credits_gen
        };
        let ui = self.ui();
        let dialog = ui.global::<CreditsDialogState>();
        dialog.set_title(s(&track.title));
        dialog.set_subtitle(s(track.artist_names()));
        dialog.set_error(SharedString::new());
        dialog.set_items(ModelRc::default());
        dialog.set_loading(true);
        dialog.set_open(true);

        let api = self.api.clone();
        let id = track.id;
        self.spawn(async move { api.credits(&id).await }, move |app, result| {
            if app.dialogs.borrow().credits_gen != generation {
                return;
            }
            let ui = app.ui();
            let dialog = ui.global::<CreditsDialogState>();
            dialog.set_loading(false);
            match result {
                Ok(credits) => {
                    let entries = format_credits(&credits);
                    dialog.set_items(ModelRc::new(VecModel::from(entries)));
                }
                Err(e) => {
                    dialog.set_error(s(tr!("Couldn't load song credits: {}", i18n::text(&e))));
                }
            }
        });
    }

    pub(in crate::app) fn close_credits(&self) {
        {
            let mut dialogs = self.dialogs.borrow_mut();
            dialogs.credits_gen = dialogs.credits_gen.wrapping_add(1);
        }
        let ui = self.ui();
        let dialog = ui.global::<CreditsDialogState>();
        dialog.set_open(false);
        dialog.set_loading(false);
        dialog.set_error(SharedString::new());
        dialog.set_items(ModelRc::default());
    }

    // -- Other versions ------------------------------------------------------

    pub(in crate::app) fn open_versions(self: &Rc<Self>, track: Track) {
        if !api::is_video_id(&track.id) {
            return;
        }
        let (original, active) = {
            let state = self.state.borrow();
            let (orig, act) = state.versions.resolve(&track);
            (orig.clone(), act.clone())
        };
        let has_override = active.id != original.id;
        let generation = {
            let mut dialogs = self.dialogs.borrow_mut();
            dialogs.versions_gen = dialogs.versions_gen.wrapping_add(1);
            dialogs.versions_track = Some(original.clone());
            dialogs.versions_list.clear();
            dialogs.versions_gen
        };

        let ui = self.ui();
        let dialog = ui.global::<VersionsDialogState>();
        dialog.set_title(s(track_heading(&original)));
        dialog.set_error(SharedString::new());
        dialog.set_has_override(has_override);
        dialog.set_items(ModelRc::default());
        dialog.set_loading(true);
        dialog.set_open(true);

        let api = self.api.clone();
        let search_track = original.clone();
        self.spawn(
            async move { api.other_versions(&search_track).await },
            move |app, result| {
                if app.dialogs.borrow().versions_gen != generation {
                    return;
                }
                let ui = app.ui();
                let dialog = ui.global::<VersionsDialogState>();
                dialog.set_loading(false);
                match result {
                    Ok(found) => {
                        let list = build_version_candidates(&original, &active, found);
                        let choices: Vec<VersionChoice> = list
                            .iter()
                            .map(|item| VersionChoice {
                                id: s(&item.id),
                                title: s(&item.title),
                                artists: s(item.artist_names()),
                                duration: s(item
                                    .duration
                                    .map(api::format_duration)
                                    .unwrap_or_default()),
                                video: item.video,
                                current: item.id == active.id,
                                art: images::cached_or_empty(item.thumb.as_deref(), images::ROW),
                            })
                            .collect();
                        dialog.set_items(ModelRc::new(VecModel::from(choices)));
                        app.load_track_thumbs(
                            &list,
                            move |d| d.versions_gen == generation,
                            |ui, index, image| {
                                let model = ui.global::<VersionsDialogState>().get_items();
                                if let Some(mut item) = model.row_data(index) {
                                    item.art = image;
                                    model.set_row_data(index, item);
                                }
                            },
                        );
                        app.dialogs.borrow_mut().versions_list = list;
                    }
                    Err(e) => {
                        dialog
                            .set_error(s(tr!("Couldn't find other versions: {}", i18n::text(&e))));
                    }
                }
            },
        );
    }

    pub(in crate::app) fn pick_version(self: &Rc<Self>, index: usize) {
        let (original, picked) = {
            let dialogs = self.dialogs.borrow();
            let Some(original) = dialogs.versions_track.clone() else {
                return;
            };
            let Some(picked) = dialogs.versions_list.get(index).cloned() else {
                return;
            };
            (original, picked)
        };
        let current_id = {
            let state = self.state.borrow();
            state.versions.resolve(&original).1.id.clone()
        };
        let reverting = picked.id == original.id;
        let changed = picked.id != current_id;
        self.close_versions();
        if !changed {
            return;
        }
        self.pick_song_version(original, picked);
        self.toast(if reverting {
            tr!("Using original version")
        } else {
            tr!("Version updated")
        });
    }

    pub(in crate::app) fn revert_version(self: &Rc<Self>) {
        let Some(original) = self.dialogs.borrow().versions_track.clone() else {
            return;
        };
        let has_override = self.state.borrow().versions.version(&original.id).is_some();
        self.close_versions();
        if !has_override {
            return;
        }
        self.revert_song_version(&original.id);
        self.toast(tr!("Using original version"));
    }

    pub(in crate::app) fn close_versions(&self) {
        {
            let mut dialogs = self.dialogs.borrow_mut();
            dialogs.versions_gen = dialogs.versions_gen.wrapping_add(1);
            dialogs.versions_track = None;
            dialogs.versions_list.clear();
        }
        let ui = self.ui();
        let dialog = ui.global::<VersionsDialogState>();
        dialog.set_open(false);
        dialog.set_loading(false);
        dialog.set_error(SharedString::new());
        dialog.set_has_override(false);
        dialog.set_items(ModelRc::default());
    }

    // -- Local file matching -------------------------------------------------

    pub(in crate::app) fn open_local_match(self: &Rc<Self>, track: Track) {
        if !track.is_local() {
            return;
        }
        let (has_override, current_match) = {
            let state = self.state.borrow();
            match state.local_matches.get(&track.id) {
                Some(MatchOverride::Matched(matched)) => {
                    (true, matched_label(&matched.title, &matched.artist))
                }
                Some(MatchOverride::Unmatched) => {
                    (true, tr!("Marked as no YouTube match").to_owned())
                }
                None => (false, tr!("Automatic match").to_owned()),
            }
        };
        let artists = track.artist_names();
        self.open_match_picker(
            MatchFor::File(track.id.clone()),
            &track.title,
            &artists,
            None,
            &current_match,
            has_override,
        );
    }

    /// Opens the song picker for `target` on a song's title, artists and
    /// length, searching for it at once.
    pub(in crate::app) fn open_match_picker(
        self: &Rc<Self>,
        target: MatchFor,
        title: &str,
        artists: &str,
        duration: Option<u32>,
        current_match: &str,
        has_override: bool,
    ) {
        let (mut file_title, query) = if artists.is_empty() {
            (title.to_owned(), title.to_owned())
        } else {
            (
                format!("{title} \u{2014} {artists}"),
                format!("{title} {artists}"),
            )
        };
        if let Some(seconds) = duration {
            file_title.push_str(" \u{00b7} ");
            file_title.push_str(&api::format_duration(seconds));
        }
        {
            let mut dialogs = self.dialogs.borrow_mut();
            dialogs.local_match_for = Some(target);
            dialogs.local_match_results.clear();
        }

        let ui = self.ui();
        let dialog = ui.global::<LocalMatchState>();
        dialog.set_file_title(s(&file_title));
        dialog.set_current_match(s(current_match));
        dialog.set_has_override(has_override);
        dialog.set_query(s(&query));
        dialog.set_error(SharedString::new());
        dialog.set_results(ModelRc::default());
        dialog.set_open(true);

        self.search_local_match(&query);
    }

    pub(in crate::app) fn search_local_match(self: &Rc<Self>, query: &str) {
        let query = query.trim();
        let generation = {
            let mut dialogs = self.dialogs.borrow_mut();
            dialogs.local_match_gen = dialogs.local_match_gen.wrapping_add(1);
            dialogs.local_match_results.clear();
            dialogs.local_match_gen
        };
        let ui = self.ui();
        let dialog = ui.global::<LocalMatchState>();
        dialog.set_query(s(query));
        dialog.set_error(SharedString::new());
        dialog.set_results(ModelRc::default());
        if query.is_empty() {
            dialog.set_loading(false);
            return;
        }
        dialog.set_loading(true);

        let api = self.api.clone();
        let q = query.to_owned();
        self.spawn(
            async move {
                api.page(&Route::Search(q, Some(SearchKind::Songs)), false)
                    .await
            },
            move |app, result| {
                if app.dialogs.borrow().local_match_gen != generation {
                    return;
                }
                let ui = app.ui();
                let dialog = ui.global::<LocalMatchState>();
                dialog.set_loading(false);
                match result {
                    Ok(page) => {
                        let songs = extract_search_songs(page);
                        let choices: Vec<LocalMatchChoice> = songs
                            .iter()
                            .map(|item| LocalMatchChoice {
                                id: s(&item.id),
                                title: s(&item.title),
                                artists: s(item.artist_names()),
                                duration: s(item
                                    .duration
                                    .map(api::format_duration)
                                    .unwrap_or_default()),
                                art: images::cached_or_empty(item.thumb.as_deref(), images::ROW),
                            })
                            .collect();
                        dialog.set_results(ModelRc::new(VecModel::from(choices)));
                        app.load_track_thumbs(
                            &songs,
                            move |d| d.local_match_gen == generation,
                            |ui, index, image| {
                                let model = ui.global::<LocalMatchState>().get_results();
                                if let Some(mut item) = model.row_data(index) {
                                    item.art = image;
                                    model.set_row_data(index, item);
                                }
                            },
                        );
                        app.dialogs.borrow_mut().local_match_results = songs;
                    }
                    Err(e) => {
                        dialog.set_error(s(i18n::text(&e)));
                    }
                }
            },
        );
    }

    /// The file being matched, with `song` handed back; for an import's row,
    /// instead closes the picker and settles the row with `song` (None for no match).
    fn file_or_settle_import(
        self: &Rc<Self>,
        song: Option<Track>,
    ) -> Option<(String, Option<Track>)> {
        let target = self.dialogs.borrow().local_match_for.clone()?;
        match target {
            MatchFor::File(path) => Some((path, song)),
            MatchFor::Import {
                history,
                generation,
                row,
            } => {
                self.close_local_match();
                self.import_row_picked(history, generation, row, song);
                None
            }
        }
    }

    pub(in crate::app) fn pick_local_match(self: &Rc<Self>, index: usize) {
        let Some(picked) = self
            .dialogs
            .borrow()
            .local_match_results
            .get(index)
            .cloned()
        else {
            return;
        };
        let Some((path, Some(picked))) = self.file_or_settle_import(Some(picked)) else {
            return;
        };
        let matched = ManualMatch {
            video_id: picked.id.clone(),
            title: picked.title.clone(),
            artist: picked.artist_names(),
        };
        let (changed, stale) = self.update_local_match(path, |m, p| m.set_match(p, matched));
        self.finish_local_match(
            changed,
            stale,
            tr!("Matched to \u{201c}{}\u{201d}", picked.title),
        );
    }

    pub(in crate::app) fn mark_local_unmatched(self: &Rc<Self>) {
        let Some((path, _)) = self.file_or_settle_import(None) else {
            return;
        };
        let (changed, stale) = self.update_local_match(path, |m, p| m.set_unmatched(p));
        self.finish_local_match(changed, stale, tr!("Marked as no YouTube match"));
    }

    pub(in crate::app) fn clear_local_match_override(self: &Rc<Self>) {
        let Some(MatchFor::File(path)) = self.dialogs.borrow().local_match_for.clone() else {
            return;
        };
        let (changed, stale) = self.update_local_match(path, |m, p| m.clear(&p));
        self.finish_local_match(changed, stale, tr!("Using automatic match"));
    }

    /// Updates `state.local_matches` for `path` and returns any replaced video ID now unused.
    fn update_local_match(
        &self,
        path: String,
        edit: impl FnOnce(&mut settings::local_matches::LocalMatches, String) -> bool,
    ) -> (bool, Option<String>) {
        let mut state = self.state.borrow_mut();
        let old_id = match state.local_matches.get(&path) {
            Some(MatchOverride::Matched(old)) => Some(old.video_id.clone()),
            _ => None,
        };
        let changed = edit(&mut state.local_matches, path);
        let stale = old_id.filter(|id| changed && !state.local_matches.has_video_id(id));
        (changed, stale)
    }

    fn finish_local_match(
        self: &Rc<Self>,
        changed: bool,
        stale_video_id: Option<String>,
        message: impl Into<String>,
    ) {
        self.close_local_match();
        if changed {
            if let Some(video_id) = stale_video_id {
                self.rt.spawn_blocking(move || {
                    crate::local::cache::LocalCache::default().remove(&video_id);
                });
            }
            self.save_local_matches_in_background();
            self.reload_own_flacs_with_overrides();
        }
        self.toast(message);
    }

    /// Closes the picker if it's open on a row of the import closing.
    pub(in crate::app) fn close_import_match(&self, history: bool) {
        let on_import = matches!(
            self.dialogs.borrow().local_match_for,
            Some(MatchFor::Import { history: on, .. }) if on == history
        );
        if on_import {
            self.close_local_match();
        }
    }

    pub(in crate::app) fn close_local_match(&self) {
        {
            let mut dialogs = self.dialogs.borrow_mut();
            dialogs.local_match_gen = dialogs.local_match_gen.wrapping_add(1);
            dialogs.local_match_for = None;
            dialogs.local_match_results.clear();
        }
        let ui = self.ui();
        let dialog = ui.global::<LocalMatchState>();
        dialog.set_open(false);
        dialog.set_loading(false);
        dialog.set_error(SharedString::new());
        dialog.set_results(ModelRc::default());
    }

    /// Writes `local_matches.json` atomically off the UI thread in ticket order.
    fn save_local_matches_in_background(self: &Rc<Self>) {
        let Some((copy, revision)) = self.state.borrow().local_matches.unsaved() else {
            return;
        };
        let ticket = settings::LOCAL_MATCHES_SAVES.ticket();
        let save = self
            .rt
            .spawn_blocking(move || copy.save(ticket).then_some(revision));
        self.spawn(save, |app, saved| {
            if let Ok(Some(revision)) = saved {
                app.state.borrow_mut().local_matches.saved_up_to(revision);
            }
        });
    }

    // -- Folders & new playlist naming ---------------------------------------

    /// Shows the folder list once its search keys are built, which ICU may build on a worker.
    fn open_folder_list(
        self: &Rc<Self>,
        target: FolderTarget,
        items: Vec<FolderItem>,
        mode: i32,
        title: &str,
        current_folder_name: &str,
    ) {
        next_gen(&self.folder_filter_gen);
        let session_gen = {
            let mut dialogs = self.dialogs.borrow_mut();
            dialogs.clear_folder_items();
            dialogs.folder_session_gen
        };
        let (title, current_folder_name) = (s(title), s(current_folder_name));
        let texts = items.iter().map(folder_item_text).collect();
        self.row_keys(texts, move |app, keys| {
            let Some(keys) = keys else {
                return;
            };
            let choices: Vec<FolderChoice> = {
                let mut dialogs = app.dialogs.borrow_mut();
                if dialogs.folder_session_gen != session_gen {
                    return;
                }
                let choices = items.iter().map(FolderItem::to_choice).collect();
                dialogs.folder_mode_target = Some(target);
                dialogs.folder_filtered_indices = (0..items.len()).collect();
                dialogs.folder_all_items = items;
                dialogs.folder_keys = keys;
                choices
            };
            let ui = app.ui();
            let dialog = ui.global::<FolderDialogState>();
            dialog.set_mode(mode);
            dialog.set_title(title);
            dialog.set_current_folder_name(current_folder_name);
            dialog.set_input_text(SharedString::new());
            dialog.set_filter(SharedString::new());
            dialog.set_items(ModelRc::new(VecModel::from(choices)));
            dialog.set_open(true);
        });
    }

    /// Folds the toggled item's new subtitle into its search key.
    fn refresh_folder_key(self: &Rc<Self>, real_index: usize) {
        let (session_gen, id, subtitle, text) = {
            let dialogs = self.dialogs.borrow();
            let Some(item) = dialogs.folder_all_items.get(real_index) else {
                return;
            };
            let text = folder_item_text(item);
            (
                dialogs.folder_session_gen,
                item.id.clone(),
                item.subtitle.clone(),
                text,
            )
        };
        self.row_keys(vec![text], move |app, keys| {
            let Some(key) = keys.and_then(|keys| keys.into_iter().next()) else {
                return;
            };
            let mut dialogs = app.dialogs.borrow_mut();
            let current = dialogs
                .folder_all_items
                .get(real_index)
                .is_some_and(|item| item.id == id && item.subtitle == subtitle);
            if dialogs.folder_session_gen == session_gen
                && current
                && let Some(slot) = dialogs.folder_keys.get_mut(real_index)
            {
                *slot = key;
            }
        });
    }

    fn apply_folder_query(&self, session_gen: u64, filter_gen: u64, parsed: Option<&RowQuery>) {
        if self.folder_filter_gen.get() != filter_gen {
            return;
        }
        let choices = {
            let mut dialogs = self.dialogs.borrow_mut();
            if dialogs.folder_session_gen != session_gen {
                return;
            }
            let indices = filter_indices(&dialogs.folder_keys, parsed);
            let choices: Vec<FolderChoice> = indices
                .iter()
                .map(|&i| dialogs.folder_all_items[i].to_choice())
                .collect();
            dialogs.folder_filtered_indices = indices;
            choices
        };
        self.ui()
            .global::<FolderDialogState>()
            .set_items(ModelRc::new(VecModel::from(choices)));
    }

    pub(in crate::app) fn open_folder_picker(self: &Rc<Self>, card: Card) {
        if card.id.is_empty() || card.id == "LM" {
            return;
        }
        let (items, current_folder_name) = {
            let state = self.state.borrow();
            let items: Vec<FolderItem> = state
                .settings
                .folders
                .iter()
                .map(|folder| FolderItem {
                    id: folder.id.clone(),
                    name: folder.name.clone(),
                    subtitle: trn!(
                        "{n} playlist",
                        "{n} playlists",
                        folder.playlists.len() as u64
                    ),
                    checked: folder
                        .playlists
                        .iter()
                        .any(|c| c.kind == card.kind && c.id == card.id),
                    card: None,
                })
                .collect();
            let current = state
                .settings
                .folder_of(card.kind, &card.id)
                .map(|f| f.name.clone())
                .unwrap_or_default();
            (items, current)
        };
        self.open_folder_list(
            FolderTarget::PickFolder(card),
            items,
            0,
            tr!("Move to folder"),
            &current_folder_name,
        );
    }

    pub(in crate::app) fn open_folder_fill(self: &Rc<Self>, folder_id: String) {
        let (folder_name, items) = {
            let state = self.state.borrow();
            let Some(folder) = state.settings.folders.iter().find(|f| f.id == folder_id) else {
                return;
            };
            (
                folder.name.clone(),
                collect_folder_playlists(&state, &folder_id),
            )
        };
        let title = tr!("Add playlists to \u{201c}{}\u{201d}", folder_name);
        self.open_folder_list(FolderTarget::FillFolder(folder_id), items, 1, &title, "");
    }

    fn open_name_dialog(&self, mode: i32, title: &str, input_text: &str, target: FolderTarget) {
        next_gen(&self.folder_filter_gen);
        {
            let mut dialogs = self.dialogs.borrow_mut();
            dialogs.folder_mode_target = Some(target);
            dialogs.clear_folder_items();
        }
        let ui = self.ui();
        let dialog = ui.global::<FolderDialogState>();
        dialog.set_mode(mode);
        dialog.set_title(s(title));
        dialog.set_current_folder_name(SharedString::new());
        dialog.set_input_text(s(input_text));
        dialog.set_filter(SharedString::new());
        dialog.set_items(ModelRc::default());
        dialog.set_open(true);
    }

    pub(in crate::app) fn open_new_playlist_dialog(&self) {
        self.open_name_dialog(2, tr!("New playlist"), "", FolderTarget::NewPlaylist);
    }

    pub(in crate::app) fn open_new_folder_dialog(&self) {
        self.open_name_dialog(3, tr!("New folder"), "", FolderTarget::NewFolder(None));
    }

    pub(in crate::app) fn open_rename_folder_dialog(&self, folder_id: String) {
        let current_name = {
            let state = self.state.borrow();
            let Some(folder) = state.settings.folders.iter().find(|f| f.id == folder_id) else {
                return;
            };
            folder.name.clone()
        };
        self.open_name_dialog(
            3,
            tr!("Rename folder"),
            &current_name,
            FolderTarget::RenameFolder(folder_id),
        );
    }

    pub(in crate::app) fn folder_dialog_toggle(self: &Rc<Self>, index: usize) {
        enum Action {
            Pick {
                card: Card,
                folder_id: String,
                folder_name: String,
                already_in: bool,
            },
            Fill {
                folder_id: String,
                real_index: usize,
                card: Card,
                was_checked: bool,
            },
        }
        let action = {
            let dialogs = self.dialogs.borrow();
            let Some(&real_index) = dialogs.folder_filtered_indices.get(index) else {
                return;
            };
            let Some(item) = dialogs.folder_all_items.get(real_index) else {
                return;
            };
            match &dialogs.folder_mode_target {
                Some(FolderTarget::PickFolder(card)) => Action::Pick {
                    card: card.clone(),
                    folder_id: item.id.clone(),
                    folder_name: item.name.clone(),
                    already_in: item.checked,
                },
                Some(FolderTarget::FillFolder(folder_id)) => {
                    let Some(card) = item.card.clone() else {
                        return;
                    };
                    Action::Fill {
                        folder_id: folder_id.clone(),
                        real_index,
                        card,
                        was_checked: item.checked,
                    }
                }
                _ => return,
            }
        };
        match action {
            Action::Pick {
                card,
                folder_id,
                folder_name,
                already_in,
            } => {
                self.close_folder_dialog();
                if already_in {
                    return;
                }
                let mut moved = false;
                self.update_settings(|s| moved = s.add_to_folder(&folder_id, card));
                if moved {
                    self.refresh_library_view();
                    self.toast(tr!("Moved to \u{201c}{}\u{201d}", folder_name));
                }
            }
            Action::Fill {
                folder_id,
                real_index,
                card,
                was_checked,
            } => {
                let subtitle = card.subtitle.clone();
                self.update_settings(|s| {
                    if was_checked {
                        s.remove_from_folder(card.kind, &card.id);
                    } else {
                        s.add_to_folder(&folder_id, card);
                    }
                });
                let updated = {
                    let mut dialogs = self.dialogs.borrow_mut();
                    dialogs.folder_all_items.get_mut(real_index).map(|item| {
                        item.checked = !was_checked;
                        let retitled = item.subtitle != subtitle;
                        item.subtitle = subtitle;
                        (item.to_choice(), retitled)
                    })
                };
                if let Some((choice, retitled)) = updated {
                    if retitled {
                        self.refresh_folder_key(real_index);
                    }
                    let model = self.ui().global::<FolderDialogState>().get_items();
                    model.set_row_data(index, choice);
                }
                self.refresh_library_view();
            }
        }
    }

    pub(in crate::app) fn folder_dialog_remove_from_folder(self: &Rc<Self>) {
        let card = {
            let dialogs = self.dialogs.borrow();
            match &dialogs.folder_mode_target {
                Some(FolderTarget::PickFolder(card)) => card.clone(),
                _ => return,
            }
        };
        self.close_folder_dialog();
        let mut removed = false;
        self.update_settings(|s| removed = s.remove_from_folder(card.kind, &card.id));
        if removed {
            self.refresh_library_view();
            self.toast(tr!("Removed from folder"));
        }
    }

    pub(in crate::app) fn folder_dialog_submit_name(self: &Rc<Self>, name: &str) {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            let playlist = matches!(
                self.dialogs.borrow().folder_mode_target,
                Some(FolderTarget::NewPlaylist)
            );
            self.toast(if playlist {
                tr!("A playlist needs a name")
            } else {
                tr!("A folder needs a name")
            });
            return;
        }
        let target = self.dialogs.borrow_mut().folder_mode_target.take();
        self.close_folder_dialog();
        match target {
            Some(FolderTarget::NewPlaylist) => {
                if self.state.borrow().signed_in {
                    self.create_empty_playlist(trimmed.to_owned());
                } else if self
                    .create_local_playlist(trimmed.to_owned(), Vec::new())
                    .is_some()
                {
                    self.toast(tr!("Created \u{201c}{}\u{201d} on this PC", trimmed));
                }
            }
            Some(FolderTarget::NewFolder(card)) => {
                let moved = card.is_some();
                let mut created = None;
                self.update_settings(|s| created = s.create_folder(trimmed, card));
                if let Some(folder) = created {
                    self.refresh_library_view();
                    self.toast(if moved {
                        tr!("Moved to \u{201c}{}\u{201d}", folder.name)
                    } else {
                        tr!("Created folder \u{201c}{}\u{201d}", folder.name)
                    });
                }
            }
            Some(FolderTarget::RenameFolder(folder_id)) => {
                let mut changed = false;
                self.update_settings(|s| changed = s.rename_folder(&folder_id, trimmed));
                if changed {
                    self.refresh_library_view();
                    self.toast(tr!("Renamed to \u{201c}{}\u{201d}", trimmed));
                }
            }
            _ => {}
        }
    }

    pub(in crate::app) fn folder_dialog_start_new_folder(&self) {
        let card = match self.dialogs.borrow_mut().folder_mode_target.take() {
            Some(FolderTarget::PickFolder(card)) => Some(card),
            _ => None,
        };
        self.open_name_dialog(3, tr!("New folder"), "", FolderTarget::NewFolder(card));
    }

    pub(in crate::app) fn folder_dialog_filter(self: &Rc<Self>, text: &str) {
        let filter_gen = next_gen(&self.folder_filter_gen);
        let session_gen = self.dialogs.borrow().folder_session_gen;
        self.row_query(text, move |app, query| {
            app.apply_folder_query(session_gen, filter_gen, query.as_ref());
        });
    }

    pub(in crate::app) fn close_folder_dialog(&self) {
        next_gen(&self.folder_filter_gen);
        {
            let mut dialogs = self.dialogs.borrow_mut();
            dialogs.folder_mode_target = None;
            dialogs.clear_folder_items();
        }
        let ui = self.ui();
        let dialog = ui.global::<FolderDialogState>();
        dialog.set_open(false);
        dialog.set_current_folder_name(SharedString::new());
        dialog.set_input_text(SharedString::new());
        dialog.set_filter(SharedString::new());
        dialog.set_items(ModelRc::default());
    }

    // -- About text ----------------------------------------------------------

    pub(in crate::app) fn open_about_text(&self) {
        let (title, text) = {
            let state = self.state.borrow();
            let Some(header) = state.page.header.as_ref() else {
                return;
            };
            let Some(description) = header.description.as_deref().filter(|d| !d.is_empty()) else {
                return;
            };
            (header.title.clone(), description.to_owned())
        };
        let ui = self.ui();
        let dialog = ui.global::<AboutTextState>();
        dialog.set_title(s(&title));
        dialog.set_text(s(&text));
        dialog.set_open(true);
    }

    pub(in crate::app) fn copy_about_text(self: &Rc<Self>) {
        let text = self.ui().global::<AboutTextState>().get_text().to_string();
        if text.is_empty() {
            return;
        }
        match crate::platform::clipboard::set_text(&text) {
            Ok(()) => self.toast(tr!("Copied")),
            Err(e) => self.toast(tr!("Couldn't copy: {}", e)),
        }
    }

    pub(in crate::app) fn close_about_text(&self) {
        let ui = self.ui();
        let dialog = ui.global::<AboutTextState>();
        dialog.set_open(false);
        dialog.set_text(SharedString::new());
    }

    // -- Duplicate removal confirmation --------------------------------------

    pub(in crate::app) fn open_dedup_confirm(&self, playlist_id: String, count: usize) {
        if count == 0 {
            return;
        }
        self.state.borrow_mut().dedup_pending = Some(playlist_id);
        let ui = self.ui();
        let dialog = ui.global::<ConfirmDedupState>();
        dialog.set_message(s(trn!(
            "Remove {n} duplicate song from this playlist? The first copy of each song will be kept.",
            "Remove {n} duplicate songs from this playlist? The first copy of each song will be kept.",
            count as u64
        )));
        dialog.set_open(true);
    }

    pub(in crate::app) fn confirm_dedup(self: &Rc<Self>) {
        let ui = self.ui();
        let dialog = ui.global::<ConfirmDedupState>();
        dialog.set_open(false);
        dialog.set_message(SharedString::new());
        let Some(playlist_id) = self.state.borrow_mut().dedup_pending.take() else {
            return;
        };
        self.remove_playlist_duplicates(playlist_id);
    }

    pub(in crate::app) fn close_dedup(&self) {
        self.state.borrow_mut().dedup_pending = None;
        let ui = self.ui();
        let dialog = ui.global::<ConfirmDedupState>();
        dialog.set_open(false);
        dialog.set_message(SharedString::new());
    }

    // -- Stats for nerds -----------------------------------------------------

    pub(in crate::app) fn open_stats(self: &Rc<Self>) {
        self.ui().global::<StatsDialogState>().set_open(true);
        self.refresh_stats();
        self.list_output_devices();
    }

    pub(in crate::app) fn close_stats(&self) {
        self.ui().global::<StatsDialogState>().set_open(false);
    }

    pub(in crate::app) fn stats_closed(&self) {
        let ui = self.ui();
        let dialog = ui.global::<StatsDialogState>();
        if !dialog.get_open() {
            dialog.set_rows(ModelRc::default());
        }
    }

    pub(in crate::app) fn copy_stats(self: &Rc<Self>) {
        let rows = self.ui().global::<StatsDialogState>().get_rows();
        let text = format_stats_text(rows.iter());
        if text.is_empty() {
            return;
        }
        match crate::platform::clipboard::set_text(&text) {
            Ok(()) => self.toast(tr!("Stats copied")),
            Err(e) => self.toast(tr!("Couldn't copy: {}", e)),
        }
    }

    pub(in crate::app) fn refresh_stats(&self) {
        let ui = self.ui();
        let dialog = ui.global::<StatsDialogState>();
        if !dialog.get_open() {
            return;
        }
        let casting = self.is_casting();
        let details = self.playing_details();
        let headphones = if casting {
            String::new()
        } else {
            self.headphones_summary()
        };
        let output = self.output_device_name();
        let rows = {
            let state = self.state.borrow();
            build_stats_rows(
                details.as_ref(),
                state.speed(),
                &state.settings,
                &headphones,
                output.as_deref(),
                casting,
            )
        };
        dialog.set_rows(ModelRc::new(VecModel::from(rows)));
    }

    // -- Lyrics search -------------------------------------------------------

    pub(in crate::app) fn open_lyrics_search(self: &Rc<Self>) {
        let Some(track) = self.searchable_current_track() else {
            return;
        };
        let (title, artist) = api::lyrics::search::names(&track);
        self.dialogs.borrow_mut().lyrics_search_track_id = Some(track.id);
        let ui = self.ui();
        let dialog = ui.global::<LyricsSearchState>();
        dialog.set_title(s(&title));
        dialog.set_artist(s(&artist));
        dialog.set_open(true);
        self.run_lyrics_search();
    }

    pub(in crate::app) fn run_lyrics_search(self: &Rc<Self>) {
        // A search after the dialog closed would have no song to pick lyrics for.
        if self.dialogs.borrow().lyrics_search_track_id.is_none() {
            return;
        }
        let ui = self.ui();
        let dialog = ui.global::<LyricsSearchState>();
        let title = dialog.get_title().trim().to_owned();
        let artist = dialog.get_artist().trim().to_owned();
        let generation = {
            let mut dialogs = self.dialogs.borrow_mut();
            dialogs.lyrics_search_gen = dialogs.lyrics_search_gen.wrapping_add(1);
            if let Some(old) = dialogs.lyrics_search_task.take() {
                old.abort();
            }
            dialogs.lyrics_search_results.clear();
            dialogs.lyrics_search_gen
        };
        dialog.set_searched(false);
        dialog.set_error(SharedString::new());
        dialog.set_results(ModelRc::default());
        if title.is_empty() {
            dialog.set_title(SharedString::new());
            dialog.set_loading(false);
            return;
        }
        dialog.set_loading(true);

        let task = self.spawn(
            async move { api::lyrics::search::results(&title, &artist).await },
            move |app, result| {
                {
                    let mut dialogs = app.dialogs.borrow_mut();
                    if dialogs.lyrics_search_gen != generation {
                        return;
                    }
                    dialogs.lyrics_search_task = None;
                }
                let ui = app.ui();
                let dialog = ui.global::<LyricsSearchState>();
                dialog.set_loading(false);
                match result {
                    Ok(found) => {
                        let model = if found.is_empty() {
                            ModelRc::default()
                        } else {
                            let choices: Vec<LyricsSearchChoice> = found
                                .iter()
                                .map(|item| LyricsSearchChoice {
                                    title: s(&item.title),
                                    artist: s(&item.artist),
                                    detail: s(format_search_detail(item)),
                                })
                                .collect();
                            ModelRc::new(VecModel::from(choices))
                        };
                        dialog.set_searched(true);
                        dialog.set_results(model);
                        app.dialogs.borrow_mut().lyrics_search_results = found;
                    }
                    Err(e) => {
                        dialog.set_error(s(tr!("Couldn't search for lyrics: {}", i18n::text(&e))));
                    }
                }
            },
        );
        self.dialogs.borrow_mut().lyrics_search_task = Some(task);
    }

    pub(in crate::app) fn pick_lyrics_search(self: &Rc<Self>, index: usize) {
        let picked = {
            let mut dialogs = self.dialogs.borrow_mut();
            if index >= dialogs.lyrics_search_results.len() {
                return;
            }
            let Some(song_id) = dialogs.lyrics_search_track_id.take() else {
                return;
            };
            let result = dialogs.lyrics_search_results.swap_remove(index);
            (song_id, result)
        };
        self.close_lyrics_search();
        self.pick_searched_lyrics(picked.0, picked.1);
    }

    pub(in crate::app) fn close_lyrics_search(&self) {
        {
            let mut dialogs = self.dialogs.borrow_mut();
            dialogs.lyrics_search_gen = dialogs.lyrics_search_gen.wrapping_add(1);
            if let Some(task) = dialogs.lyrics_search_task.take() {
                task.abort();
            }
            dialogs.lyrics_search_track_id = None;
            dialogs.lyrics_search_results.clear();
            dialogs.lyrics_search_results.shrink_to_fit();
        }
        self.ui().global::<LyricsSearchState>().set_open(false);
    }

    pub(in crate::app) fn lyrics_search_closed(&self) {
        let ui = self.ui();
        let dialog = ui.global::<LyricsSearchState>();
        if !dialog.get_open() {
            dialog.set_loading(false);
            dialog.set_searched(false);
            dialog.set_title(SharedString::new());
            dialog.set_artist(SharedString::new());
            dialog.set_error(SharedString::new());
            dialog.set_results(ModelRc::default());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        api::{
            QueueMode,
            lyrics::{Lyrics, Source},
        },
        audio::PlayingFormat,
    };

    fn song(id: &str, title: &str) -> Track {
        Track {
            id: id.into(),
            title: title.into(),
            ..Default::default()
        }
    }

    #[test]
    fn formats_credits_and_builds_version_lists() {
        let credits = vec![
            Credit {
                role: "Performed by".into(),
                names: vec!["Tame Impala".into(), "Kevin Parker".into()],
            },
            Credit {
                role: "Written by".into(),
                names: vec!["Kevin Parker".into()],
            },
        ];
        let entries = format_credits(&credits);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].role, "Performed by");
        assert_eq!(entries[0].names, "Tame Impala, Kevin Parker");
        assert_eq!(entries[1].names, "Kevin Parker");

        let orig = song("aaaaaaaaaaa", "Original");
        let picked = song("bbbbbbbbbbb", "Live");
        let alt = song("ccccccccccc", "Acoustic");
        // No alternatives and no override -> empty so the empty state shows.
        assert!(build_version_candidates(&orig, &orig, Vec::new()).is_empty());
        // With an override, both original and picked appear even if search returns nothing.
        let ids: Vec<String> = build_version_candidates(&orig, &picked, Vec::new())
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(ids, ["aaaaaaaaaaa", "bbbbbbbbbbb"]);
        // Deduplicates and skips invalid IDs.
        let ids: Vec<String> = build_version_candidates(
            &orig,
            &picked,
            vec![orig.clone(), alt.clone(), alt, song("bad", "Bad")],
        )
        .into_iter()
        .map(|t| t.id)
        .collect();
        assert_eq!(ids, ["aaaaaaaaaaa", "bbbbbbbbbbb", "ccccccccccc"]);
    }

    #[test]
    fn extracts_unique_youtube_songs_and_filters_folder_items() {
        let page = Page {
            sections: vec![Section::Tracks {
                title: String::new(),
                tracks: vec![
                    song("aaaaaaaaaaa", "One"),
                    song("aaaaaaaaaaa", "Dup"),
                    song(r"C:\Music\local.flac", "Local"),
                    song("bbbbbbbbbbb", "Two"),
                ],
                mode: QueueMode::Radio,
                numbered: false,
            }],
            ..Default::default()
        };
        let ids: Vec<String> = extract_search_songs(page)
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(ids, ["aaaaaaaaaaa", "bbbbbbbbbbb"]);

        let item = |name: &str, subtitle: &str| FolderItem {
            id: String::new(),
            name: name.into(),
            subtitle: subtitle.into(),
            checked: false,
            card: None,
        };
        let texts: Vec<String> = [
            item("Chill Mix", "12 songs"),
            item("Workout", "In \u{201c}Gym\u{201d}"),
            item("BEYONC\u{00c9}", "Lounge"),
        ]
        .iter()
        .map(folder_item_text)
        .collect();
        let keys = crate::app::browse::row_search::keys_for(&texts);
        let search = |q: &str| filter_indices(&keys, RowQuery::new(q).as_ref());
        assert_eq!(search("  "), [0, 1, 2]);
        assert_eq!(search("CHILL"), [0]);
        assert_eq!(search("gym"), [1]);
        assert_eq!(search("beyonce lounge"), [2]);
        assert!(
            search("beyoncelounge").is_empty(),
            "never across name and subtitle"
        );
        assert!(search("jazz").is_empty());
    }

    #[test]
    fn clear_folder_items_releases_backing_capacity() {
        let mut dialogs = Dialogs {
            folder_all_items: vec![FolderItem {
                id: "1".into(),
                name: "Chill".into(),
                subtitle: String::new(),
                checked: false,
                card: None,
            }],
            folder_keys: vec!["chill".into()],
            folder_filtered_indices: vec![0],
            ..Dialogs::default()
        };
        dialogs.clear_folder_items();
        assert_eq!(dialogs.folder_all_items.capacity(), 0);
        assert_eq!(dialogs.folder_keys.capacity(), 0);
        assert_eq!(dialogs.folder_filtered_indices.capacity(), 0);
        assert_eq!(dialogs.folder_session_gen, 1);
    }

    #[test]
    fn formats_khz_and_signed_db() {
        assert_eq!(format_khz(48_000), "48 kHz");
        assert_eq!(format_khz(44_100), "44.1 kHz");
        assert_eq!(format_khz(96_000), "96 kHz");
        assert_eq!(format_khz(88_200), "88.2 kHz");
        assert_eq!(format_khz(22_050), "22.1 kHz");

        assert_eq!(format_signed_db(1.2), "+1.2 dB");
        assert_eq!(format_signed_db(-3.4), "-3.4 dB");
        assert_eq!(format_signed_db(0.0), "0.0 dB");
        assert_eq!(format_signed_db(-0.0), "0.0 dB");
        assert_eq!(format_signed_db(-0.04), "0.0 dB");
        assert_eq!(format_signed_db(0.04), "0.0 dB");
        assert_eq!(format_signed_db(0.05), "+0.1 dB");
        assert_eq!(format_signed_db(-0.05), "-0.1 dB");
    }

    #[test]
    fn summarises_stereo_combinations() {
        let mut settings = Settings::default();
        assert_eq!(stereo_summary(&settings), "Off");

        settings.crossfeed = Crossfeed::Light;
        assert_eq!(stereo_summary(&settings), "Crossfeed");

        settings.crossfeed = Crossfeed::Strong;
        settings.mono = true;
        assert_eq!(stereo_summary(&settings), "Crossfeed, Mono");

        settings.balance = -0.25;
        assert_eq!(stereo_summary(&settings), "Crossfeed, Mono, Left 25%");

        settings.crossfeed = Crossfeed::Off;
        settings.mono = false;
        settings.balance = 0.5;
        assert_eq!(stereo_summary(&settings), "Right 50%");

        settings.balance = 0.001;
        assert_eq!(stereo_summary(&settings), "Off");

        settings.mono = true;
        settings.balance = -1.0;
        assert_eq!(stereo_summary(&settings), "Mono, Left 100%");
    }

    #[test]
    fn builds_stats_rows_in_exact_order() {
        let details = PlayingDetails {
            codec: "flac".into(),
            bitrate_kbps: 912.6,
            size: 24_500_000,
            itag: 774,
            premium: true,
            loudness_db: Some(-3.4),
            format: Some(PlayingFormat {
                sample_rate: 44_100,
                channels: 2,
                bit_depth: Some(24),
                file_size: 24_500_000,
                from_copy: false,
                gain: Some(10.0_f32.powf(-1.2 / 20.0)),
                output_rate: Some(48_000),
            }),
            source: Some(AudioSource::Streaming),
            serving_client: Some("WEB_REMIX"),
        };
        let settings = Settings {
            equaliser: true,
            equaliser_gains: [1.0; crate::audio::eq::BANDS.len()],
            crossfeed: Crossfeed::Medium,
            mono: false,
            balance: -0.2,
            reverb: Reverb::Hall,
            ..Settings::default()
        };

        let rows = build_stats_rows(
            Some(&details),
            1.25,
            &settings,
            "Sennheiser HD 650",
            Some("USB DAC"),
            false,
        );
        let pairs: Vec<(&str, &str)> = rows
            .iter()
            .map(|r| (r.name.as_str(), r.value.as_str()))
            .collect();
        assert_eq!(
            pairs,
            [
                ("Codec", "FLAC"),
                ("Bitrate", "913 kbps"),
                ("Sample rate", "44.1 kHz"),
                ("Bit depth", "24-bit"),
                ("Channels", "Stereo"),
                ("itag", "774"),
                ("File size", "24.5 MB"),
                ("Client", "WEB_REMIX"),
                ("Premium", "Yes"),
                ("Source", "Streaming"),
                ("Loudness", "-3.4 dB"),
                ("Normalisation", "-1.2 dB"),
                ("Speed", "1.25\u{00d7}"),
                ("Equaliser", "Custom"),
                ("Headphone correction", "Sennheiser HD 650"),
                ("Stereo", "Crossfeed, Left 20%"),
                ("Reverb", "Hall"),
                ("Output", "USB DAC"),
                ("Output sample rate", "48 kHz"),
            ]
        );

        let copied = format_stats_text(rows);
        assert!(copied.starts_with("Codec: FLAC\nBitrate: 913 kbps\n"));
        assert!(copied.ends_with("\nOutput sample rate: 48 kHz"));
    }

    #[test]
    fn omits_unknown_stats_rows_and_falls_back_to_format_size() {
        let settings = Settings::default();
        let minimal = build_stats_rows(None, 1.0, &settings, "Off", None, false);
        let pairs: Vec<(&str, &str)> = minimal
            .iter()
            .map(|r| (r.name.as_str(), r.value.as_str()))
            .collect();
        assert_eq!(
            pairs,
            [
                ("Speed", "1\u{00d7}"),
                ("Equaliser", "Off"),
                ("Headphone correction", "Off"),
                ("Stereo", "Off"),
                ("Reverb", "Off"),
            ]
        );
        assert_eq!(format_stats_text(Vec::new()), "");

        let local_details = PlayingDetails {
            codec: "opus".into(),
            format: Some(PlayingFormat {
                sample_rate: 48_000,
                channels: 1,
                bit_depth: None,
                file_size: 842_000,
                from_copy: false,
                gain: None,
                output_rate: None,
            }),
            source: Some(AudioSource::YourFile),
            ..PlayingDetails::default()
        };
        let local_settings = Settings {
            reverb: Reverb::Room,
            ..Settings::default()
        };
        let local_rows = build_stats_rows(
            Some(&local_details),
            1.0,
            &local_settings,
            "Off",
            None,
            false,
        );
        let local_pairs: Vec<(&str, &str)> = local_rows
            .iter()
            .map(|r| (r.name.as_str(), r.value.as_str()))
            .collect();
        assert_eq!(
            local_pairs,
            [
                ("Codec", "OPUS"),
                ("Sample rate", "48 kHz"),
                ("Channels", "Mono"),
                ("File size", "842 KB"),
                ("Premium", "No"),
                ("Source", "Your file"),
                ("Normalisation", "Off"),
                ("Speed", "1\u{00d7}"),
                ("Equaliser", "Off"),
                ("Headphone correction", "Off"),
                ("Stereo", "Off"),
                ("Reverb", "Room"),
            ]
        );

        // cached and downloaded sources, cathedral reverb and a positive loudness
        let legacy_details = PlayingDetails {
            codec: "aac".into(),
            bitrate_kbps: 256.0,
            premium: true,
            loudness_db: Some(1.2),
            source: Some(AudioSource::CachedCopy),
            serving_client: Some("VISIONOS"),
            ..PlayingDetails::default()
        };
        let cathedral_settings = Settings {
            reverb: Reverb::Cathedral,
            ..Settings::default()
        };
        let legacy_rows = build_stats_rows(
            Some(&legacy_details),
            1.0,
            &cathedral_settings,
            "Off",
            None,
            false,
        );
        let find = |name: &str| {
            legacy_rows
                .iter()
                .find(|r| r.name == name)
                .map(|r| r.value.as_str())
        };
        assert_eq!(find("Source"), Some("Cached copy"));
        assert_eq!(find("Loudness"), Some("+1.2 dB"));
        assert_eq!(find("Reverb"), Some("Cathedral"));
        assert_eq!(find("Sample rate"), None);
        assert_eq!(find("Normalisation"), None);

        let download_details = PlayingDetails {
            source: Some(AudioSource::Download),
            ..legacy_details
        };
        let download_rows =
            build_stats_rows(Some(&download_details), 1.0, &settings, "Off", None, false);
        assert_eq!(
            download_rows
                .iter()
                .find(|r| r.name == "Source")
                .map(|r| r.value.as_str()),
            Some("Downloaded")
        );
    }

    #[test]
    fn omits_local_dsp_rows_while_casting_and_keeps_cast_output() {
        let settings = Settings {
            equaliser: true,
            equaliser_gains: [1.0; crate::audio::eq::BANDS.len()],
            crossfeed: Crossfeed::Medium,
            mono: true,
            balance: -0.25,
            reverb: Reverb::Hall,
            ..Settings::default()
        };

        // casting with no local details reports only the Cast device as output
        let cast_only = build_stats_rows(
            None,
            1.5,
            &settings,
            "Sennheiser HD 650",
            Some("Living Room TV"),
            true,
        );
        let pairs: Vec<(&str, &str)> = cast_only
            .iter()
            .map(|r| (r.name.as_str(), r.value.as_str()))
            .collect();
        assert_eq!(pairs, [("Output", "Living Room TV")]);

        // unknown Cast output with no details emits no stale local DSP rows
        assert!(build_stats_rows(None, 1.5, &settings, "Sennheiser HD 650", None, true).is_empty());

        // even when details carry local format gain and output rate, all seven DSP rows stay hidden
        let details = PlayingDetails {
            codec: "opus".into(),
            bitrate_kbps: 146.4,
            itag: 251,
            size: 4_200_000,
            premium: false,
            loudness_db: Some(-2.5),
            format: Some(PlayingFormat {
                sample_rate: 48_000,
                channels: 2,
                bit_depth: None,
                file_size: 4_200_000,
                from_copy: false,
                gain: Some(0.5),
                output_rate: Some(96_000),
            }),
            source: Some(AudioSource::Streaming),
            serving_client: Some("ANDROID"),
        };
        let cast_with_details = build_stats_rows(
            Some(&details),
            1.5,
            &settings,
            "Sennheiser HD 650",
            Some("Kitchen Speaker"),
            true,
        );
        let names: Vec<&str> = cast_with_details.iter().map(|r| r.name.as_str()).collect();
        for omitted in [
            "Normalisation",
            "Equaliser",
            "Headphone correction",
            "Stereo",
            "Reverb",
            "Output sample rate",
            "Speed",
        ] {
            assert!(
                !names.contains(&omitted),
                "unexpected local DSP row {omitted}"
            );
        }
        assert_eq!(
            cast_with_details
                .iter()
                .find(|r| r.name == "Output")
                .map(|r| r.value.as_str()),
            Some("Kitchen Speaker")
        );
        assert!(names.contains(&"Codec"));
    }

    #[test]
    fn formats_lyrics_search_details() {
        let synced = SearchResult {
            source: Source::Lrclib,
            record: "42".into(),
            title: "Song".into(),
            artist: "Band".into(),
            duration: Some(200),
            lyrics: Lyrics {
                lines: vec!["Line".into()],
                starts: vec![1.0],
                ..Lyrics::default()
            },
        };
        assert_eq!(
            format_search_detail(&synced),
            "LRCLIB \u{00b7} Synced \u{00b7} 3:20"
        );

        let plain_no_len = SearchResult {
            source: Source::NetEase,
            record: "99".into(),
            title: "Song".into(),
            artist: "Band".into(),
            duration: None,
            lyrics: Lyrics::plain("Line", String::new()),
        };
        assert_eq!(
            format_search_detail(&plain_no_len),
            "NetEase Cloud Music \u{00b7} Plain"
        );

        let zero_len = SearchResult {
            duration: Some(0),
            ..synced.clone()
        };
        assert_eq!(format_search_detail(&zero_len), "LRCLIB \u{00b7} Synced");

        let long_plain = SearchResult {
            source: Source::Lrclib,
            duration: Some(3725),
            ..plain_no_len
        };
        assert_eq!(
            format_search_detail(&long_plain),
            "LRCLIB \u{00b7} Plain \u{00b7} 1:02:05"
        );
    }
}
