//! Signing in to YouTube Music and keeping the session, the sidebar's
//! playlists and pins, and scrobbling to Last.fm and ListenBrainz.

pub(super) mod scrobble;
pub(super) mod spotify;

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet, VecDeque},
    rc::Rc,
    time::Duration,
};

use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};

use super::{
    App, artwork, browse::items::bare_card, now_playing::lyrics::PassCheck, session::Flush,
};
use crate::{
    Api as ApiGlobal, CardItem, OtherAccountItem, SettingsExtras,
    api::{Account, AccountChannel, Api, Card, Route, SignedInAccount},
    google_sign_in::{self, SignIn, Site},
    i18n::tr,
    images, settings,
};

/// The least time between cookie checks, after one that didn't find the
/// cookie rejected.
const SIGN_IN_RECHECK_AFTER: Duration = Duration::from_secs(10 * 60);
/// Less often than an open YouTube tab, as a cookie found stale is renewed
/// when YouTube answers signed out.
const ROTATE_COOKIES_EVERY: Duration = Duration::from_secs(60 * 60);
/// How long a saved account picture stands in before asking YouTube again.
const ACCOUNT_CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
// Height of one sidebar LibraryRow in logical pixels (`ui/shell/sidebar.slint`).
const SIDEBAR_ROW_HEIGHT: f32 = 64.0;
// Cap populated sidebar icons so scrolling long libraries stays light in RAM.
const SIDEBAR_KEEP_ART: usize = 32;
/// Settings' Account tab (`ui/dialogs/settings.slint`).
const ACCOUNT_SETTINGS_TAB: i32 = 4;

#[derive(Default)]
struct SidebarArt {
    generation: u64,
    items: Vec<Option<(String, SharedString)>>,
    requested: HashSet<usize>,
    populated: VecDeque<usize>,
    held: Vec<usize>,
    last: usize,
}

impl SidebarArt {
    fn reset(&mut self, items: Vec<Option<(String, SharedString)>>) -> Vec<usize> {
        self.generation += 1;
        self.items = items;
        let len = self.items.len();
        // Re-ask only rows still loading so empty art-keys aren't stranded after a rebuild.
        let in_flight: Vec<usize> = self
            .requested
            .iter()
            .copied()
            .filter(|i| *i < len && !self.populated.contains(i))
            .collect();
        self.requested.clear();
        self.populated.clear();
        self.held.retain(|&i| i < len);
        in_flight
    }

    fn hold(&mut self, index: usize) {
        if !self.held.contains(&index) {
            self.held.push(index);
        }
    }

    fn hide(&mut self) {
        self.generation += 1;
        let in_flight: Vec<usize> = self
            .requested
            .iter()
            .copied()
            .filter(|i| !self.populated.contains(i))
            .collect();
        for index in in_flight {
            self.hold(index);
        }
        self.requested.clear();
    }

    fn clear_requested(&mut self, generation: u64, index: usize) {
        if self.generation == generation {
            self.requested.remove(&index);
        }
    }

    fn mark_populated(&mut self, index: usize, visible_rows: usize) -> Vec<usize> {
        self.populated.retain(|&i| i != index);
        self.populated.push_back(index);
        let cap = SIDEBAR_KEEP_ART.max(visible_rows.saturating_add(16));
        let anchor = self.last;
        let mut evicted = Vec::new();
        while self.populated.len() > cap {
            let Some(pos) = self
                .populated
                .iter()
                .position(|&old| old != index && old.abs_diff(anchor) > visible_rows)
            else {
                break;
            };
            let Some(old) = self.populated.remove(pos) else {
                break;
            };
            self.requested.remove(&old);
            evicted.push(old);
        }
        evicted
    }
}

thread_local! {
    // Tracks sidebar thumbnail URLs and bounded populated indices on the UI thread.
    static SIDEBAR_ART: RefCell<SidebarArt> = RefCell::default();
    // Bumped when Account settings hides or the account changes, so late avatars drop.
    static ACCOUNTS_AVATAR_GEN: Cell<u64> = const { Cell::new(0) };
    // Set while a refused brand channel is being swapped for the login's own.
    static CHANNEL_FALLBACK: Cell<bool> = const { Cell::new(false) };
}

fn bump_accounts_avatar_gen() {
    ACCOUNTS_AVATAR_GEN.with(|slot| slot.set(slot.get().wrapping_add(1)));
}

fn accounts_avatar_gen() -> u64 {
    ACCOUNTS_AVATAR_GEN.with(Cell::get)
}

enum AccountRefresh {
    Cached(Account),
    Fetched(crate::api::Result<Option<Account>>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SignOutOutcome {
    Stale,
    SignedOut,
    HandedOver,
}

/// Routes showing the account's own feeds, reloaded once YouTube signs it out.
fn reload_on_expired_sign_out(route: &Route) -> bool {
    matches!(
        route,
        Route::Home | Route::HomeMood(_) | Route::Library | Route::History | Route::Search(..)
    )
}

struct AccountsView {
    active_name: SharedString,
    on_brand_channel: bool,
    channel_names: Vec<SharedString>,
    channel_current: i32,
    other_ids: Vec<u64>,
    other_items: Vec<OtherAccountItem>,
}

/// Account settings' rows, with the other logins' IDs in row order.
fn build_accounts_view(
    accounts: &[SignedInAccount],
    channels: Option<&(u64, Vec<AccountChannel>)>,
    avatars: &HashMap<u64, Image>,
    include_others: bool,
) -> AccountsView {
    let active = accounts.iter().find(|account| account.is_active);
    let active_name = active
        .and_then(|account| account.account.as_ref())
        .map(|account| SharedString::from(account.name.as_str()))
        .unwrap_or_default();
    let on_brand_channel = active.is_some_and(|account| account.page.is_some());
    let (channel_names, channel_current) = match (active, channels) {
        (Some(cur), Some((login, list))) if *login == cur.id => {
            let names = list
                .iter()
                .map(|channel| SharedString::from(channel.account.name.as_str()))
                .collect();
            let current = list
                .iter()
                .position(|channel| channel.page == cur.page)
                .map_or(-1, |index| index as i32);
            (names, current)
        }
        _ => (Vec::new(), -1),
    };
    let mut other_ids = Vec::new();
    let mut other_items = Vec::new();
    if include_others {
        for account in accounts.iter().filter(|account| !account.is_active) {
            other_ids.push(account.id);
            other_items.push(OtherAccountItem {
                name: account
                    .account
                    .as_ref()
                    .map(|info| SharedString::from(info.name.as_str()))
                    .unwrap_or_default(),
                photo: avatars.get(&account.id).cloned().unwrap_or_default(),
            });
        }
    }
    AccountsView {
        active_name,
        on_brand_channel,
        channel_names,
        channel_current,
        other_ids,
        other_items,
    }
}

fn collect_pending_avatars(
    accounts: &[SignedInAccount],
    avatars: &HashMap<u64, Image>,
) -> Vec<(u64, String)> {
    accounts
        .iter()
        .filter(|account| !account.is_active && !avatars.contains_key(&account.id))
        .filter_map(|account| {
            let url = account.account.as_ref()?.photo.as_deref()?;
            (!url.is_empty()).then(|| (account.id, url.to_owned()))
        })
        .collect()
}

#[derive(Clone, Copy)]
struct AvatarGuard {
    avatar_gen: u64,
    account_gen: u64,
    id: u64,
}

impl AvatarGuard {
    fn matches(
        self,
        avatar_gen: u64,
        account_gen: u64,
        tab_shown: bool,
        other_ids: &[u64],
    ) -> bool {
        tab_shown
            && avatar_gen == self.avatar_gen
            && account_gen == self.account_gen
            && other_ids.contains(&self.id)
    }
}

/// Other logins' pictures, bar any the active one shares.
fn inactive_avatar_urls<'a>(
    accounts: &'a [SignedInAccount],
    active_photo: Option<&str>,
) -> Vec<&'a str> {
    accounts
        .iter()
        .filter(|account| !account.is_active)
        .filter_map(|account| account.account.as_ref()?.photo.as_deref())
        .filter(|url| !url.is_empty() && active_photo != Some(*url))
        .collect()
}

fn refresh_matches(
    expected_gen: u64,
    current_gen: u64,
    expected_id: u64,
    active_id: Option<u64>,
    expected_page: Option<&str>,
    active_page: Option<&str>,
) -> bool {
    expected_gen == current_gen && active_id == Some(expected_id) && active_page == expected_page
}

enum SwitchTarget {
    Account(u64),
    Channel(u64, Option<String>),
}

/// Drops the last account's saved data, and loads the local playlists once
/// signed out, as a signed-in start skips them.
async fn finish_account_io(signed_in: bool) -> Option<settings::LocalLibrary> {
    tokio::task::spawn_blocking(move || {
        settings::remove_account_data();
        (!signed_in).then(settings::LocalLibrary::load)
    })
    .await
    .ok()
    .flatten()
}

/// The channel picked at `index`, unless the list is another login's or it's already active.
fn target_channel_page(
    channels: Option<&(u64, Vec<AccountChannel>)>,
    active_id: Option<u64>,
    active_page: Option<&str>,
    index: usize,
) -> Option<Option<String>> {
    let (login, list) = channels?;
    if active_id != Some(*login) {
        return None;
    }
    let page = list.get(index)?.page.as_deref();
    if page == active_page {
        return None;
    }
    Some(page.map(str::to_owned))
}

impl App {
    pub(super) fn sign_in(self: &Rc<Self>, cookie: String) {
        if cookie.trim().is_empty() {
            self.ui()
                .set_sign_in_error(tr!("Paste your cookies first.").into());
            return;
        }
        let ui = self.ui();
        ui.set_signing_in(true);
        ui.set_sign_in_error(SharedString::new());
        // Any held edit goes while the old cookie still works.
        self.commit_undo_then(move |app| app.swap_sign_in(cookie));
    }

    /// Answers still on their way go with the account before, so they're
    /// dropped rather than saved over the new one's once its data is cleared.
    fn retire_account(&self) {
        let mut state = self.state.borrow_mut();
        state.account += 1;
        // A failure like "Needs sign-in" was the old account's, not the next one's.
        state.download_failed.clear();
    }

    /// Nothing changed after all, so asks again for what `retire_account` dropped.
    fn account_unchanged(self: &Rc<Self>) {
        let signed_in = self.state.borrow().signed_in;
        if signed_in {
            self.load_library();
        }
        self.reload();
    }

    fn swap_sign_in(self: &Rc<Self>, cookie: String) {
        let was_signed_in = self.state.borrow().signed_in;
        self.retire_account();
        let api = self.api.clone();
        self.spawn(
            async move {
                api.sign_in(&cookie).await?;
                Ok::<_, String>(finish_account_io(api.has_cookie()).await)
            },
            move |app, result| {
                let ui = app.ui();
                ui.set_signing_in(false);
                match result {
                    Ok(local_library) => {
                        app.end_story_soundtrack(false);
                        if was_signed_in {
                            app.set_paused(true);
                        }
                        app.account_changed(false, false, local_library);
                        // Fresh, so a restart within the hour renews them no sooner.
                        app.renew_sign_in_after(ROTATE_COOKIES_EVERY);
                    }
                    Err(e) => {
                        ui.set_sign_in_error(tr!("Sign-in failed: {}", e).into());
                        app.account_unchanged();
                    }
                }
            },
        );
    }

    /// The active login's picture, or the one saved in settings before it had its own.
    pub(in crate::app) fn active_account_photo_url(&self) -> Option<String> {
        if !self.state.borrow().signed_in {
            return None;
        }
        self.api
            .active_account()
            .and_then(|a| a.photo)
            .or_else(|| self.state.borrow().settings.account_photo.clone())
    }

    fn clear_account_photo(&self) {
        let ui = self.ui();
        ui.set_account_photo(Image::default());
        ui.global::<SettingsExtras>()
            .set_active_account_photo(Image::default());
    }

    /// Resets what belonged to the last account after a sign-in, switch,
    /// channel pick or sign-out.
    fn account_changed(
        self: &Rc<Self>,
        quietly: bool,
        same_login: bool,
        local_library: Option<settings::LocalLibrary>,
    ) {
        // One made before the switch still goes with the last account.
        self.undo_with_account();
        self.cancel_upload();
        let signed_in = self.api.has_cookie();
        let brand_channel = self.api.is_brand_channel();
        {
            let mut state = self.state.borrow_mut();
            state.signed_in = signed_in;
            state.brand_channel = brand_channel;
            state.account += 1;
            state.page_cache.clear();
            state.page_cache.shrink_to_fit();
            state.drop_in_flight_pages();
            state.history_cache = None;
            state.sort_generation = state.sort_generation.wrapping_add(1);
            state.home_chips = Vec::new();
            state.page_edits.clear();
            state.page_edits.shrink_to_fit();
            state.library.clear();
            state.library.shrink_to_fit();
            state.library_artists_ids.clear();
            state.library_artists_ids.shrink_to_fit();
            state.library_artists_names.clear();
            state.library_artists_names.shrink_to_fit();
            state.library_artists_rev = None;
            state.liked_artist_ids.clear();
            state.liked_artist_ids.shrink_to_fit();
            state.liked_artist_names.clear();
            state.liked_artist_names.shrink_to_fit();
            state.liked_artists_rev = None;
            state.song_library = None;
            state.radar_reading = false;
            state.radar_refreshed_at = None;
            state.playback.prefetched.clear();
            state.playback.prefetched.shrink_to_fit();
            state.playback.forget_queued();
            state.playback.autoplay_tried_gen = None;
            state.playback.exhausted_autoplay_seed = None;
            if !signed_in && let Some(local_library) = local_library {
                state.local_library = local_library;
            }
        }
        // Its pings refuse to go under the new cookie.
        self.report_watchtime(Flush::Last);
        self.cancel_prefetches(None);
        self.cancel_home_art_prefetch();
        self.player.clear_next();
        self.cast_account_changed();
        if let Some(ahead) = self.home_ahead.take() {
            ahead.abort();
        }
        if !same_login {
            if let Some(load) = self.channels_load.take() {
                load.abort();
            }
            *self.channels.borrow_mut() = None;
        }
        bump_accounts_avatar_gen();
        {
            let mut avatars = self.account_avatars.borrow_mut();
            avatars.clear();
            avatars.shrink_to_fit();
        }
        self.clear_ratings();
        self.forget_related();
        crate::streams::evict_po_tokens();
        if !signed_in {
            crate::streams::evict_solver();
            crate::streams::evict_player();
        }
        self.premium.reset();
        self.retain_live_transfers_for_current_scope();
        self.update_settings(|s| {
            s.premium_account = false;
            s.no_premium = false;
            s.account_photo = None;
        });
        let ui = self.ui();
        ui.global::<ApiGlobal>().set_signed_in(signed_in);
        self.clear_account_photo();
        ui.set_library_error(SharedString::new());
        self.offer_edits();
        // Settings closes below unless quiet; a quiet change refills it itself.
        self.sync_accounts_ui_for(&self.api.accounts(), false);
        self.list_library();
        if signed_in {
            if let Some(url) = self.active_account_photo_url() {
                self.show_account_photo(url);
            }
            self.load_library();
            self.refresh_account(true);
            self.renew_sign_in_when_due();
            if let Some(id) = self.playing_id() {
                self.load_rating(id);
            }
        } else {
            self.cookie_timer.stop();
        }
        if !quietly {
            ui.set_settings_open(false);
            ui.set_sign_in_open(false);
            self.toast(if signed_in {
                tr!("Signed in")
            } else {
                tr!("Signed out")
            });
            self.show_fresh(if signed_in {
                Route::Library
            } else {
                Route::Home
            });
        }
    }

    pub(in crate::app) fn switch_account_at(self: &Rc<Self>, index: usize) {
        let id = self.other_account_ids.borrow().get(index).copied();
        if let Some(id) = id {
            self.switch_account(id);
        }
    }

    /// Sends held edits under the old account, then switches off the UI thread.
    /// A `fallback` happens behind the user's back, so it neither pauses nor navigates.
    fn switch_identity(self: &Rc<Self>, target: SwitchTarget, fallback: bool) {
        let account = self.state.borrow().account;
        self.commit_undo_then(move |app| {
            if app.state.borrow().account != account {
                if fallback {
                    CHANNEL_FALLBACK.set(false);
                }
                return;
            }
            app.retire_account();
            let same_login = matches!(target, SwitchTarget::Channel(..));
            let expected_id = match &target {
                SwitchTarget::Account(id) | SwitchTarget::Channel(id, _) => *id,
            };
            let expected_page = match &target {
                SwitchTarget::Account(_) => None,
                SwitchTarget::Channel(_, page) => Some(page.clone()),
            };
            let api = app.api.clone();
            app.spawn(
                async move {
                    let changed = match target {
                        SwitchTarget::Account(id) => api.switch_account(id).await,
                        SwitchTarget::Channel(id, page) => api.choose_channel(id, page).await,
                    };
                    if !changed {
                        return Ok((false, None));
                    }
                    Ok::<_, String>((true, finish_account_io(api.has_cookie()).await))
                },
                move |app, result| {
                    if fallback {
                        CHANNEL_FALLBACK.set(false);
                    }
                    // A panicked switch counts as no change.
                    let Ok((true, local_library)) = result else {
                        return app.account_unchanged();
                    };
                    let Some((active_id, active_page)) = app.api.active_identity() else {
                        return;
                    };
                    if active_id != expected_id {
                        return;
                    }
                    if let Some(page) = expected_page
                        && active_page != page
                    {
                        return;
                    }
                    app.end_story_soundtrack(false);
                    if !fallback {
                        app.set_paused(true);
                        app.account_changed(false, same_login, local_library);
                        return;
                    }
                    app.account_changed(true, same_login, local_library);
                    app.toast(tr!(
                        "That channel isn't available, so Lily went back to your main one."
                    ));
                    if app.accounts_tab_shown() {
                        app.show_accounts();
                    }
                    let reload = reload_on_expired_sign_out(&app.state.borrow().route);
                    if reload {
                        app.reload();
                    }
                },
            );
        });
    }

    pub(in crate::app) fn switch_account(self: &Rc<Self>, id: u64) {
        if self.api.active_account_id() == Some(id) {
            return;
        }
        self.switch_identity(SwitchTarget::Account(id), false);
    }

    pub(in crate::app) fn choose_channel(self: &Rc<Self>, index: usize) {
        let Some((active_id, active_page)) = self.api.active_identity() else {
            return;
        };
        let page = {
            let channels = self.channels.borrow();
            target_channel_page(
                channels.as_ref(),
                Some(active_id),
                active_page.as_deref(),
                index,
            )
        };
        if let Some(page) = page {
            self.switch_identity(SwitchTarget::Channel(active_id, page), false);
        }
    }

    pub(in crate::app) fn remove_account_at(self: &Rc<Self>, index: usize) {
        let id = self.other_account_ids.borrow().get(index).copied();
        if let Some(id) = id {
            self.remove_account(id);
        }
    }

    /// Removes another login quietly, or signs out should it have become the active one.
    fn remove_account(self: &Rc<Self>, id: u64) {
        if self.api.active_account_id() != Some(id) {
            let evict_url = self
                .api
                .accounts()
                .into_iter()
                .find(|entry| entry.id == id)
                .and_then(|entry| entry.account?.photo);
            let api = self.api.clone();
            self.spawn(
                async move { api.remove_inactive_account(id).await.then_some(()) },
                move |app, removed| {
                    if removed.is_none() {
                        return;
                    }
                    app.account_avatars.borrow_mut().remove(&id);
                    if let Some(url) = evict_url
                        && app.active_account_photo_url().as_deref() != Some(url.as_str())
                    {
                        images::evict(&url);
                    }
                    app.sync_accounts_ui();
                },
            );
            return;
        }
        self.sign_out();
    }

    pub(in crate::app) fn accounts_tab_shown(&self) -> bool {
        if self.art_hidden.get() {
            return false;
        }
        let ui = self.ui();
        ui.get_settings_open() && ui.get_settings_tab() == ACCOUNT_SETTINGS_TAB
    }

    pub(in crate::app) fn sync_accounts_ui(&self) {
        let accounts = self.api.accounts();
        self.sync_accounts_ui_for(&accounts, self.accounts_tab_shown());
    }

    fn sync_accounts_ui_for(&self, accounts: &[SignedInAccount], include_others: bool) {
        let view = {
            let channels = self.channels.borrow();
            let avatars = self.account_avatars.borrow();
            build_accounts_view(accounts, channels.as_ref(), &avatars, include_others)
        };
        if include_others {
            self.account_avatars
                .borrow_mut()
                .retain(|id, _| view.other_ids.contains(id));
        }
        *self.other_account_ids.borrow_mut() = view.other_ids;
        let ui = self.ui();
        let prefs = ui.global::<SettingsExtras>();
        prefs.set_active_account_name(view.active_name);
        prefs.set_on_brand_channel(view.on_brand_channel);
        prefs.set_channel_names(if view.channel_names.is_empty() {
            ModelRc::default()
        } else {
            ModelRc::new(VecModel::from(view.channel_names))
        });
        prefs.set_channel_current(view.channel_current);
        prefs.set_other_accounts(if view.other_items.is_empty() {
            ModelRc::default()
        } else {
            ModelRc::new(VecModel::from(view.other_items))
        });
    }

    /// Fills Account settings, decoding other logins' pictures only while it shows.
    pub(in crate::app) fn show_accounts(self: &Rc<Self>) {
        if self.art_hidden.get() {
            return;
        }
        let accounts = self.api.accounts();
        let active_id = accounts
            .iter()
            .find(|account| account.is_active)
            .map(|a| a.id);
        let pending = {
            let mut avatars = self.account_avatars.borrow_mut();
            let mut to_fetch = Vec::new();
            for (id, url) in collect_pending_avatars(&accounts, &avatars) {
                if let Some(image) = images::cached(&url, images::AVATAR) {
                    avatars.insert(id, image);
                } else {
                    to_fetch.push((id, url));
                }
            }
            to_fetch
        };
        self.sync_accounts_ui_for(&accounts, true);
        let ui = self.ui();
        ui.global::<SettingsExtras>()
            .set_active_account_photo(ui.get_account_photo());
        if !pending.is_empty() {
            let avatar_gen = accounts_avatar_gen();
            let account_gen = self.state.borrow().account;
            for (id, url) in pending {
                self.load_other_account_avatar(
                    AvatarGuard {
                        avatar_gen,
                        account_gen,
                        id,
                    },
                    url,
                );
            }
        }
        if let Some(login) = active_id {
            self.load_channels(login);
        }
    }

    /// Lets go of Account settings' pictures and rows once it's out of sight.
    pub(in crate::app) fn hide_accounts(&self) {
        bump_accounts_avatar_gen();
        if let Some(load) = self.channels_load.take() {
            load.abort();
            // Or reopening it would take the empty placeholder as loaded.
            *self.channels.borrow_mut() = None;
        }
        {
            let mut avatars = self.account_avatars.borrow_mut();
            avatars.clear();
            avatars.shrink_to_fit();
        }
        {
            let mut ids = self.other_account_ids.borrow_mut();
            ids.clear();
            ids.shrink_to_fit();
        }
        let accounts = self.api.accounts();
        let active_photo = self.active_account_photo_url();
        for url in inactive_avatar_urls(&accounts, active_photo.as_deref()) {
            images::evict(url);
        }
        let ui = self.ui();
        let prefs = ui.global::<SettingsExtras>();
        prefs.set_channel_names(ModelRc::default());
        prefs.set_channel_current(-1);
        prefs.set_other_accounts(ModelRc::default());
        prefs.set_active_account_photo(Image::default());
    }

    fn other_avatar_wanted(&self, guard: AvatarGuard) -> bool {
        guard.matches(
            accounts_avatar_gen(),
            self.state.borrow().account,
            self.accounts_tab_shown(),
            &self.other_account_ids.borrow(),
        )
    }

    fn load_other_account_avatar(self: &Rc<Self>, guard: AvatarGuard, url: String) {
        let still = move |app: &Rc<Self>| app.other_avatar_wanted(guard);
        self.load_image_while(Some(url), images::AVATAR, still, move |app, image| {
            if !still(app) {
                return;
            }
            let index = app
                .other_account_ids
                .borrow()
                .iter()
                .position(|&other| other == guard.id);
            let Some(index) = index else {
                return;
            };
            app.account_avatars
                .borrow_mut()
                .insert(guard.id, image.clone());
            let model = app.ui().global::<SettingsExtras>().get_other_accounts();
            if let Some(mut item) = model.row_data(index) {
                item.photo = image;
                model.set_row_data(index, item);
            } else {
                app.sync_accounts_ui();
            }
        });
    }

    /// Once per login, as its channels stay the same across channel switches.
    pub(in crate::app) fn load_channels(self: &Rc<Self>, login: u64) {
        if self
            .channels
            .borrow()
            .as_ref()
            .is_some_and(|(cached, _)| *cached == login)
        {
            return;
        }
        if let Some(old) = self.channels_load.take() {
            old.abort();
        }
        *self.channels.borrow_mut() = Some((login, Vec::new()));
        let task_id = Rc::new(Cell::new(None::<tokio::task::Id>));
        let expected_id = Rc::clone(&task_id);
        let api = self.api.clone();
        let handle = self.spawn(async move { api.channels().await }, move |app, result| {
            let is_current = match app.channels_load.take() {
                Some(current) if Some(current.id()) == expected_id.get() => true,
                other => {
                    app.channels_load.set(other);
                    false
                }
            };
            if !is_current {
                return;
            }
            let still = app.api.active_account_id() == Some(login);
            match result {
                Ok(found) if still => {
                    *app.channels.borrow_mut() = Some((login, found));
                    app.sync_accounts_ui();
                }
                Ok(_) => {
                    *app.channels.borrow_mut() = None;
                }
                Err(e) => {
                    log::warn!("could not load account channels: {e}");
                    *app.channels.borrow_mut() = None;
                }
            }
        });
        task_id.set(Some(handle.id()));
        self.channels_load.set(Some(handle));
    }

    pub(super) fn sign_in_with_google(self: &Rc<Self>) {
        self.open_sign_in(&google_sign_in::GOOGLE);
    }

    /// One sign-in window at a time, as both share WebView2's folder.
    pub(super) fn open_sign_in(self: &Rc<Self>, site: &'static Site) {
        if let Some(open) = self.sign_in_window.borrow().as_ref()
            && std::ptr::eq(open.site(), site)
        {
            // Brings back whichever window holds the page, which off Windows
            // is the page's own.
            open.present();
            return;
        }
        self.close_sign_in();
        self.stop_lyrics_pass();
        // Each step is deferred: WebView2 calls back from inside its own
        // events, and the window must not be dropped from its own handler.
        let weak = Rc::downgrade(self);
        let on_page = move || {
            let weak = weak.clone();
            Timer::single_shot(Duration::ZERO, move || {
                if let Some(app) = weak.upgrade() {
                    app.check_sign_in_window();
                }
            });
        };
        let open = match SignIn::open(site) {
            Ok(open) => open,
            Err(e) => return self.sign_in_failed(site, &e),
        };
        let weak = Rc::downgrade(self);
        open.window().on_resized(move || {
            if let Some(app) = weak.upgrade()
                && let Some(open) = app.sign_in_window.borrow().as_ref()
            {
                open.fit();
            }
        });
        let weak = Rc::downgrade(self);
        open.window().window().on_close_requested(move || {
            let weak = weak.clone();
            Timer::single_shot(Duration::ZERO, move || {
                if let Some(app) = weak.upgrade() {
                    app.close_sign_in();
                }
            });
            slint::CloseRequestResponse::HideWindow
        });
        *self.sign_in_window.borrow_mut() = Some(open);
        let ui = self.ui();
        if site.is_google() {
            ui.set_sign_in_error(SharedString::new());
            ui.set_signing_in_browser(true);
        } else {
            ui.set_spotify_signing_in(true);
        }

        // Windows creates the window a moment after it is shown. The page is
        // attached with the window out of its cell, as WebView2 pumps
        // messages meanwhile, which may call back into the app.
        let weak = Rc::downgrade(self);
        let attempts = Cell::new(0);
        self.sign_in_timer
            .start(TimerMode::Repeated, Duration::from_millis(50), move || {
                let Some(app) = weak.upgrade() else { return };
                // The lyrics check's WebView2 shares the folder.
                if matches!(*app.lyrics_pass.borrow(), Some(PassCheck::Starting)) {
                    return;
                }
                let Some(mut open) = app.sign_in_window.borrow_mut().take() else {
                    app.sign_in_timer.stop();
                    return;
                };
                let result = open.attach(on_page.clone());
                let ui = app.ui();
                // Closed while attaching, so it goes rather than being kept hidden.
                if !ui.get_signing_in_browser() && !ui.get_spotify_signing_in() {
                    app.sign_in_timer.stop();
                    return;
                }
                *app.sign_in_window.borrow_mut() = Some(open);
                attempts.set(attempts.get() + 1);
                match result {
                    Ok(false) if attempts.get() < 100 => return,
                    Ok(false) => app.sign_in_failed(site, "the sign-in window did not open"),
                    Ok(true) => {}
                    Err(e) => app.sign_in_failed(site, &e),
                }
                app.sign_in_timer.stop();
                // Off Windows the page's load callback only raises a flag its
                // own thread can't turn into a UI check: poll for the session
                // here, so the window closes and the cookies are taken as soon
                // as the page reaches the session URL signed in.
                #[cfg(not(windows))]
                app.watch_sign_in_window();
            });
    }

    fn sign_in_failed(self: &Rc<Self>, site: &'static Site, error: &str) {
        log::warn!("{error}");
        self.close_sign_in();
        if site.is_google() {
            self.ui().set_sign_in_error(
                tr!(
                    "Couldn't sign in with Google: {}. You can paste cookies instead.",
                    error
                )
                .into(),
            );
        } else {
            self.toast(tr!("Couldn't sign in to Spotify: {}", error));
        }
    }

    /// Off Windows: asks the page for its session a few times a second while
    /// its window is open, for sign-in completion (the page thread can't
    /// call back into the UI).
    #[cfg(not(windows))]
    fn watch_sign_in_window(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.sign_in_timer
            .start(TimerMode::Repeated, Duration::from_millis(300), move || {
                let Some(app) = weak.upgrade() else { return };
                if app.sign_in_window.borrow().is_none() {
                    app.sign_in_timer.stop();
                    return;
                }
                app.check_sign_in_window();
            });
    }

    fn check_sign_in_window(self: &Rc<Self>) {
        let session = self
            .sign_in_window
            .borrow()
            .as_ref()
            .and_then(|open| Some((open.site().is_google(), open.session()?)));
        let Some((google, cookie)) = session else {
            return;
        };
        self.close_sign_in();
        if google {
            self.sign_in(cookie);
        } else {
            self.spotify_signed_in(cookie);
        }
    }

    pub(super) fn close_sign_in(&self) {
        if let Some(open) = self.sign_in_window.borrow_mut().take() {
            let _ = open.window().hide();
        }
        let ui = self.ui();
        ui.set_signing_in_browser(false);
        ui.set_spotify_signing_in(false);
    }

    pub(super) fn load_library(self: &Rc<Self>) {
        let api = self.api.clone();
        // Signing in or out meanwhile makes the playlists another account's.
        let account = self.state.borrow().account;
        let generation = {
            let mut state = self.state.borrow_mut();
            state.library_generation += 1;
            state.library_generation
        };
        // Cleared as it tries again, so Retry shows it did something.
        self.ui().set_library_error(SharedString::new());
        self.spawn(
            async move { api.library_playlists().await },
            move |app, result| {
                let current = {
                    let state = app.state.borrow();
                    state.account == account && state.library_generation == generation
                };
                if !current {
                    return;
                }
                match result {
                    Ok(cards) => {
                        app.show_library(cards.clone());
                        app.rt
                            .spawn_blocking(move || settings::save_library(&cards));
                    }
                    Err(e) => {
                        log::warn!("{e}");
                        app.ui()
                            .set_library_error(tr!("Couldn't load your playlists: {}", e).into());
                    }
                }
            },
        );
    }

    /// The sidebar's playlists, as saved by the last run or freshly loaded,
    /// in YouTube's order.
    pub(super) fn show_library(self: &Rc<Self>, cards: Vec<Card>) {
        self.state.borrow_mut().library = cards;
        self.list_library();
    }

    // Lists pinned playlists, folders, unfiled YouTube playlists, then local playlists lazily.
    pub(super) fn list_library(self: &Rc<Self>) {
        use crate::app::browse::items::{
            folder_card_item, local_playlist_card_item, local_playlist_thumb,
        };
        let (items, art) = {
            let state = self.state.borrow();
            let mut items = Vec::new();
            let mut art = Vec::new();
            if state.signed_in {
                let mut filed = HashSet::new();
                for folder in &state.settings.folders {
                    for card in &folder.playlists {
                        filed.insert(card.id.as_str());
                    }
                }
                let ordered = pinned_first(&state.library, &state.settings.pinned);
                for &(card, pin) in &ordered {
                    if pin.is_none() {
                        break;
                    }
                    let item = CardItem {
                        pinned: true,
                        ..bare_card(card)
                    };
                    let need = card.thumb.clone().map(|url| (url, item.id.clone()));
                    items.push(item);
                    art.push(need);
                }
                for folder in &state.settings.folders {
                    items.push(folder_card_item(folder));
                    art.push(None);
                }
                for (card, pin) in ordered {
                    if pin.is_some() || filed.contains(card.id.as_str()) {
                        continue;
                    }
                    let item = bare_card(card);
                    let need = card.thumb.clone().map(|url| (url, item.id.clone()));
                    items.push(item);
                    art.push(need);
                }
            }
            for playlist in state.local_library.playlists() {
                let item = local_playlist_card_item(playlist);
                let need = local_playlist_thumb(playlist).map(|url| (url, item.id.clone()));
                items.push(item);
                art.push(need);
            }
            (items, art)
        };
        let in_flight = SIDEBAR_ART.with_borrow_mut(|slot| slot.reset(art));
        self.library.set_vec(items);
        for index in in_flight {
            self.load_sidebar_art(index);
        }
    }

    // Holds any in-flight sidebar artwork loads while hidden, keeping populated rows tracked.
    pub(super) fn hide_sidebar_art(&self) {
        SIDEBAR_ART.with_borrow_mut(SidebarArt::hide);
    }

    // Reloads only the visible sidebar icons held while hidden instead of rebuilding the model.
    pub(super) fn restore_sidebar_art(self: &Rc<Self>) {
        let held = SIDEBAR_ART.with_borrow_mut(|slot| std::mem::take(&mut slot.held));
        for index in held {
            self.load_sidebar_art(index);
        }
    }

    // Defers sidebar artwork requests until Slint's layout pass finishes.
    pub(in crate::app) fn on_sidebar_art(self: &Rc<Self>, index: usize) {
        let app = Rc::clone(self);
        Timer::single_shot(Duration::ZERO, move || app.load_sidebar_art(index));
    }

    fn load_sidebar_art(self: &Rc<Self>, index: usize) {
        if self.art_hidden.get() {
            SIDEBAR_ART.with_borrow_mut(|slot| slot.hold(index));
            return;
        }
        let Some(row) = self
            .library
            .row_data(index)
            .filter(|item| item.art.size().width == 0)
        else {
            return;
        };
        let Some((generation, url, id)) = SIDEBAR_ART.with_borrow_mut(|slot| {
            slot.last = index;
            let (url, id) = slot.items.get(index)?.as_ref()?;
            if *id != row.id {
                return None;
            }
            let url = url.clone();
            let id = id.clone();
            slot.requested
                .insert(index)
                .then_some((slot.generation, url, id))
        }) else {
            return;
        };
        let wanted = move |app: &Rc<Self>| {
            if app.art_hidden.get() {
                SIDEBAR_ART.with_borrow_mut(|slot| slot.hold(index));
                return false;
            }
            SIDEBAR_ART.with_borrow(|slot| slot.generation == generation)
        };
        self.load_image_or(
            Some(url),
            images::ROW,
            wanted,
            move |app, image| {
                if !wanted(app) {
                    return;
                }
                if let Some(mut item) = app.library.row_data(index)
                    && item.id == id
                    && item.art.size().width == 0
                {
                    item.art = image;
                    app.library.set_row_data(index, item);
                    let visible = artwork::visible_rows(&app.ui(), SIDEBAR_ROW_HEIGHT);
                    let evicted =
                        SIDEBAR_ART.with_borrow_mut(|slot| slot.mark_populated(index, visible));
                    for old in evicted {
                        if let Some(mut old_item) = app.library.row_data(old)
                            && old_item.art.size().width > 0
                        {
                            old_item.art = Image::default();
                            app.library.set_row_data(old, old_item);
                        }
                    }
                } else {
                    SIDEBAR_ART.with_borrow_mut(|slot| slot.clear_requested(generation, index));
                }
            },
            move |app| {
                let hidden = app.art_hidden.get();
                SIDEBAR_ART.with_borrow_mut(|slot| {
                    if hidden {
                        slot.hold(index);
                    }
                    slot.clear_requested(generation, index);
                });
            },
        );
    }

    /// Waits for YouTube to answer a signed-in request as signed out, then
    /// checks the cookie, as the session can end at any time.
    pub(super) fn watch_sign_in(self: &Rc<Self>) {
        let api = self.api.clone();
        self.spawn(async move { api.sign_in_lost().await }, |app, ()| {
            app.check_sign_in();
        });
    }

    fn check_sign_in(self: &Rc<Self>) {
        let (signed_in, account) = {
            let state = self.state.borrow();
            (state.signed_in, state.account)
        };
        // An answer to a request sent before the cookie was removed.
        let Some(session_id) = self.api.active_account_id().filter(|_| signed_in) else {
            return self.watch_sign_in();
        };
        let api = self.api.clone();
        self.spawn(
            async move {
                // A stale cookie may only need renewing, which the first check of a run can beat.
                match api.cookie_valid().await {
                    Some(false) => {
                        if api.active_account_id() != Some(session_id) {
                            return None;
                        }
                        renew(&api).await;
                        if api.active_account_id() != Some(session_id) {
                            return None;
                        }
                        api.cookie_valid().await
                    }
                    valid => valid,
                }
            },
            move |app, valid| {
                let current_gen = app.state.borrow().account;
                // Signing in, switching or signing out meanwhile makes it another account's answer.
                if current_gen != account || app.api.active_account_id() != Some(session_id) {
                    return app.watch_sign_in();
                }
                if valid == Some(false) {
                    // A channel the login lost access to isn't the login ending: back to
                    // its own channel, whose next answer signed out checks the login itself.
                    if app.api.is_brand_channel() {
                        // One at a time, as the watch re-arms before the switch lands.
                        if !CHANNEL_FALLBACK.replace(true) {
                            log::warn!("the brand channel was refused, so back to its login's");
                            app.switch_identity(SwitchTarget::Channel(session_id, None), true);
                        }
                        return app.watch_sign_in();
                    }
                    return app.sign_in_expired(session_id);
                }
                if valid == Some(true) && app.api.active_account().is_none() {
                    app.refresh_account(true);
                }
                // A while, so every answer doesn't re-check the cookie.
                let weak = Rc::downgrade(app);
                Timer::single_shot(SIGN_IN_RECHECK_AFTER, move || {
                    if let Some(app) = weak.upgrade() {
                        app.watch_sign_in();
                    }
                });
            },
        );
    }

    /// Drops the refused login, handing over to another should one be saved.
    fn sign_in_expired(self: &Rc<Self>, session_id: u64) {
        log::warn!("the stored sign-in was rejected");
        self.sign_out_inner(session_id, true, |app, outcome| {
            if outcome == SignOutOutcome::SignedOut {
                app.toast(tr!("YouTube signed you out"));
                let reload = reload_on_expired_sign_out(&app.state.borrow().route);
                if reload {
                    app.reload();
                }
            }
            app.watch_sign_in();
        });
    }

    /// Asks YouTube for the account's name and picture at most once a day, unless `force`.
    pub(in crate::app) fn refresh_account(self: &Rc<Self>, force: bool) {
        let (account_gen, signed_in) = {
            let state = self.state.borrow();
            (state.account, state.signed_in)
        };
        if !signed_in {
            return;
        }
        let Some((session_id, page, saved, api)) = self.api.active_snapshot() else {
            return;
        };
        let expected_page = page.clone();
        self.spawn(
            async move {
                if !force && let Some(saved) = saved {
                    let due = tokio::task::spawn_blocking(|| {
                        settings::account_check_due(ACCOUNT_CHECK_EVERY)
                    })
                    .await
                    .unwrap_or(true);
                    if !due {
                        return Some(AccountRefresh::Cached(saved));
                    }
                }
                let result = api.account().await;
                if let Ok(Some(found)) = &result {
                    let found_save = found.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        api.remember_account(found_save, session_id, page.as_deref());
                    })
                    .await;
                }
                Some(AccountRefresh::Fetched(result))
            },
            move |app, result| {
                let current_gen = app.state.borrow().account;
                let (active_id, active_page) = app
                    .api
                    .active_identity()
                    .map_or((None, None), |(id, page)| (Some(id), page));
                if !refresh_matches(
                    account_gen,
                    current_gen,
                    session_id,
                    active_id,
                    expected_page.as_deref(),
                    active_page.as_deref(),
                ) {
                    return;
                }
                match result {
                    Some(AccountRefresh::Cached(saved)) => {
                        if let Some(url) = saved.photo {
                            let changed =
                                app.state.borrow().settings.account_photo.as_ref() != Some(&url);
                            if changed {
                                app.update_settings(|s| s.account_photo = Some(url.clone()));
                            }
                            app.show_account_photo(url);
                        }
                    }
                    Some(AccountRefresh::Fetched(Ok(Some(found)))) => {
                        app.rt.spawn_blocking(settings::save_account_checked);
                        let changed = app.state.borrow().settings.account_photo != found.photo;
                        if changed {
                            app.update_settings(|s| s.account_photo = found.photo.clone());
                        }
                        match found.photo {
                            Some(url) => app.show_account_photo(url),
                            None => app.clear_account_photo(),
                        }
                        app.sync_accounts_ui();
                    }
                    Some(AccountRefresh::Fetched(Ok(None))) | None => {}
                    Some(AccountRefresh::Fetched(Err(e))) => {
                        log::warn!("could not load the account: {e}");
                    }
                }
            },
        );
    }

    pub(super) fn show_account_photo(self: &Rc<Self>, url: String) {
        if self.art_hidden.get() {
            return;
        }
        let account = self.state.borrow().account;
        let shown = url.clone();
        let still = move |app: &Rc<Self>| {
            if app.art_hidden.get() || app.state.borrow().account != account {
                return false;
            }
            app.active_account_photo_url().as_deref() == Some(shown.as_str())
        };
        let check = still.clone();
        self.load_image_while(Some(url), images::AVATAR, still, move |app, image| {
            if !check(app) {
                return;
            }
            let ui = app.ui();
            if app.accounts_tab_shown() {
                ui.global::<SettingsExtras>()
                    .set_active_account_photo(image.clone());
            }
            ui.set_account_photo(image);
        });
    }

    /// Renews the active login's cookies on its own clock.
    pub(super) fn renew_sign_in_when_due(self: &Rc<Self>) {
        let (signed_in, account) = {
            let state = self.state.borrow();
            (state.signed_in, state.account)
        };
        if !signed_in {
            self.cookie_timer.stop();
            return;
        }
        let due = self.api.renewal_due(ROTATE_COOKIES_EVERY);
        if !due.is_zero() {
            self.renew_sign_in_after(due);
            return;
        }
        let api = self.api.clone();
        self.spawn(
            async move {
                // The full interval on failure too, so the timer never spins.
                renew(&api).await;
                Some(ROTATE_COOKIES_EVERY)
            },
            move |app, after| {
                if app.state.borrow().account == account {
                    app.renew_sign_in_after(after.unwrap_or(ROTATE_COOKIES_EVERY));
                }
            },
        );
    }

    fn renew_sign_in_after(self: &Rc<Self>, after: Duration) {
        self.after(&self.cookie_timer, after, |app| {
            app.renew_sign_in_when_due()
        });
    }

    pub(in crate::app) fn sign_out(self: &Rc<Self>) {
        let account = self.state.borrow().account;
        let Some(session_id) = self.api.active_account_id() else {
            return;
        };
        // Any held edit goes while the old cookie still works.
        self.commit_undo_then(move |app| {
            let current_gen = app.state.borrow().account;
            if current_gen != account || app.api.active_account_id() != Some(session_id) {
                return;
            }
            app.sign_out_inner(session_id, false, |_, _| {});
        });
    }

    fn sign_out_inner(
        self: &Rc<Self>,
        session_id: u64,
        quietly: bool,
        after: impl FnOnce(&Rc<Self>, SignOutOutcome) + 'static,
    ) {
        self.retire_account();
        let api = self.api.clone();
        self.spawn(
            async move {
                let Some(produced_rev) = api.sign_out_id(session_id).await else {
                    return Ok((None, None));
                };
                Ok::<_, String>((
                    Some(produced_rev),
                    finish_account_io(api.has_cookie()).await,
                ))
            },
            move |app, result| {
                // A panicked sign-out is stale, so `after` still runs.
                let (produced_rev, local_library) = result.unwrap_or_default();
                // Another change since has the last word.
                if produced_rev != Some(app.api.store_revision()) {
                    app.account_unchanged();
                    after(app, SignOutOutcome::Stale);
                    return;
                }
                app.end_story_soundtrack(false);
                let hands_over = app.api.has_cookie();
                // Uploads play only signed in, so Play must re-resolve rather than resume.
                let playing_upload = app.state.borrow().queue.current().is_some_and(|t| t.upload);
                if playing_upload {
                    app.stop();
                } else if hands_over {
                    app.set_paused(true);
                }
                // Handing over to another login is never quiet.
                app.account_changed(quietly && !hands_over, false, local_library);
                after(
                    app,
                    if hands_over {
                        SignOutOutcome::HandedOver
                    } else {
                        SignOutOutcome::SignedOut
                    },
                );
            },
        );
    }
}

async fn renew(api: &Api) {
    if let Err(e) = api.rotate_cookies().await {
        log::warn!("could not renew the sign-in: {e}");
    }
}

/// `cards` with the pinned ones first, in the order they were pinned, then
/// the rest in theirs, each with its place among the pins. A pin not among
/// them is passed over.
fn pinned_first<'a>(cards: &'a [Card], pins: &settings::Pins) -> Vec<(&'a Card, Option<usize>)> {
    let mut sorted: Vec<_> = cards
        .iter()
        .map(|card| (card, pins.position(card.kind, &card.id)))
        .collect();
    sorted.sort_by_key(|&(_, pin)| pin.unwrap_or(usize::MAX));
    sorted
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::CardKind;

    #[test]
    fn pinned_playlists_lead_in_the_order_pinned() {
        let cards = ["a", "b", "c", "d"].map(|id| Card::bare(CardKind::Playlist, id, ""));
        let mut pins = settings::Pins::default();
        for (kind, id) in [
            (CardKind::Playlist, "d"),
            (CardKind::Playlist, "gone"),
            (CardKind::Album, "c"),
            (CardKind::Playlist, "b"),
        ] {
            pins.add(Card::bare(kind, id, ""));
        }
        let order: Vec<(&str, Option<usize>)> = pinned_first(&cards, &pins)
            .iter()
            .map(|(c, pin)| (c.id.as_str(), *pin))
            .collect();
        assert_eq!(
            order,
            [("d", Some(0)), ("b", Some(3)), ("a", None), ("c", None)]
        );
    }

    #[test]
    fn sidebar_art_evicts_only_off_screen_rows_and_clears_failed_requests() {
        let mut art = SidebarArt::default();
        let items = (0..80)
            .map(|i| {
                Some((
                    format!("https://example.com/{i}"),
                    SharedString::from(i.to_string()),
                ))
            })
            .collect();
        assert!(art.reset(items).is_empty());
        let visible = 10;
        for i in 0..SIDEBAR_KEEP_ART {
            art.last = i;
            art.requested.insert(i);
            assert!(art.mark_populated(i, visible).is_empty());
        }
        art.last = SIDEBAR_KEEP_ART;
        art.requested.insert(SIDEBAR_KEEP_ART);
        assert_eq!(art.mark_populated(SIDEBAR_KEEP_ART, visible), vec![0]);
        assert!(!art.requested.contains(&0));
        assert!(art.requested.contains(&SIDEBAR_KEEP_ART));

        // Scrolling back to the top protects rows near `last` and evicts far rows instead.
        art.last = 1;
        art.requested.insert(0);
        assert_eq!(art.mark_populated(0, visible), vec![12]);
        assert!(art.populated.contains(&1));
        assert!(!art.requested.contains(&12));

        // Tall portrait viewport showing > 32 rows never evicts visible rows.
        let mut tall = SidebarArt::default();
        for i in 0..60 {
            tall.last = i;
            tall.requested.insert(i);
            assert!(tall.mark_populated(i, 62).is_empty());
        }

        // Failed request clears only for the matching generation.
        let generation = art.generation;
        art.requested.insert(70);
        art.clear_requested(generation + 1, 70);
        assert!(art.requested.contains(&70));
        art.clear_requested(generation, 70);
        assert!(!art.requested.contains(&70));

        // Hiding holds in-flight requests and keeps populated rows tracked.
        let populated_before = art.populated.clone();
        art.requested.insert(71);
        art.hide();
        assert!(art.requested.is_empty());
        assert_eq!(art.populated, populated_before);
        assert!(art.held.contains(&71));
    }

    #[test]
    fn pinned_first_skips_pins_missing_from_switched_account_library() {
        let mut pins = settings::Pins::default();
        for id in ["acct_a_1", "shared", "acct_a_2"] {
            pins.add(Card::bare(CardKind::Playlist, id, ""));
        }
        let account_b_library =
            ["acct_b_1", "shared", "acct_b_2"].map(|id| Card::bare(CardKind::Playlist, id, ""));
        let order: Vec<(&str, Option<usize>)> = pinned_first(&account_b_library, &pins)
            .iter()
            .map(|(card, pin)| (card.id.as_str(), *pin))
            .collect();
        assert_eq!(
            order,
            [("shared", Some(1)), ("acct_b_1", None), ("acct_b_2", None)]
        );
        assert!(pinned_first(&[], &pins).is_empty());
    }

    #[test]
    fn accounts_view_syncs_active_channels_and_other_accounts() {
        use slint::{Rgba8Pixel, SharedPixelBuffer};

        let active_acct = Account {
            name: "Band".into(),
            handle: Some("@band".into()),
            photo: Some("https://yt3.ggpht.com/band=s88-rj".into()),
        };
        let other_acct = Account {
            name: "Second".into(),
            handle: Some("@second".into()),
            photo: Some("https://yt3.ggpht.com/second=s88-rj".into()),
        };
        let accounts = vec![
            SignedInAccount {
                id: 3,
                account: None,
                page: None,
                is_active: false,
            },
            SignedInAccount {
                id: 1,
                account: Some(active_acct),
                page: Some("111".into()),
                is_active: true,
            },
            SignedInAccount {
                id: 7,
                account: Some(other_acct),
                page: Some("999".into()),
                is_active: false,
            },
        ];
        let channels = (
            1_u64,
            vec![
                AccountChannel {
                    account: Account {
                        name: "Own".into(),
                        handle: None,
                        photo: None,
                    },
                    page: None,
                },
                AccountChannel {
                    account: Account {
                        name: "Band".into(),
                        handle: None,
                        photo: None,
                    },
                    page: Some("111".into()),
                },
            ],
        );
        let mut avatars = HashMap::new();
        avatars.insert(
            7,
            Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::new(2, 2)),
        );

        let shown = build_accounts_view(&accounts, Some(&channels), &avatars, true);
        assert_eq!(shown.active_name.as_str(), "Band");
        assert!(shown.on_brand_channel);
        let names: Vec<&str> = shown
            .channel_names
            .iter()
            .map(SharedString::as_str)
            .collect();
        assert_eq!(names, vec!["Own", "Band"]);
        assert_eq!(shown.channel_current, 1);
        assert_eq!(shown.other_ids, vec![3, 7]);
        assert_eq!(shown.other_items.len(), 2);
        assert_eq!(shown.other_items[0].name.as_str(), "");
        assert_eq!(shown.other_items[0].photo.size().width, 0);
        assert_eq!(shown.other_items[1].name.as_str(), "Second");
        assert_eq!(shown.other_items[1].photo.size().width, 2);

        // hiding Account settings leaves inactive models empty while keeping active metadata fresh
        let hidden = build_accounts_view(&accounts, Some(&channels), &avatars, false);
        assert_eq!(hidden.active_name.as_str(), "Band");
        assert!(hidden.on_brand_channel);
        assert_eq!(hidden.channel_current, 1);
        assert!(hidden.other_ids.is_empty());
        assert!(hidden.other_items.is_empty());

        // channels cached for another login never bleed into the active account
        let stale_channels = (99_u64, channels.1.clone());
        let stale = build_accounts_view(&accounts, Some(&stale_channels), &avatars, true);
        assert!(stale.channel_names.is_empty());
        assert_eq!(stale.channel_current, -1);

        // signed-out state clears every field
        let signed_out = build_accounts_view(&[], Some(&channels), &avatars, true);
        assert_eq!(signed_out.active_name.as_str(), "");
        assert!(!signed_out.on_brand_channel);
        assert!(signed_out.channel_names.is_empty());
        assert_eq!(signed_out.channel_current, -1);
        assert!(signed_out.other_ids.is_empty());
        assert!(signed_out.other_items.is_empty());
    }

    #[test]
    fn collect_pending_avatars_skips_active_cached_and_empty_urls() {
        use slint::{Rgba8Pixel, SharedPixelBuffer};

        let make = |id: u64, photo: Option<&str>, is_active: bool| SignedInAccount {
            id,
            account: Some(Account {
                name: format!("User {id}"),
                handle: None,
                photo: photo.map(str::to_owned),
            }),
            page: None,
            is_active,
        };
        let accounts = vec![
            make(1, Some("https://yt3.ggpht.com/active=s88-rj"), true),
            make(2, Some("https://yt3.ggpht.com/cached=s88-rj"), false),
            make(3, Some("https://yt3.ggpht.com/need-a=s88-rj"), false),
            make(4, Some(""), false),
            make(5, None, false),
            SignedInAccount {
                id: 6,
                account: None,
                page: None,
                is_active: false,
            },
            make(7, Some("https://yt3.ggpht.com/need-b=s88-rj"), false),
        ];
        let mut avatars = HashMap::new();
        avatars.insert(
            2,
            Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::new(2, 2)),
        );

        assert_eq!(
            collect_pending_avatars(&accounts, &avatars),
            vec![
                (3, "https://yt3.ggpht.com/need-a=s88-rj".into()),
                (7, "https://yt3.ggpht.com/need-b=s88-rj".into()),
            ]
        );
    }

    #[test]
    fn avatar_guard_blocks_stale_loads() {
        let guard = AvatarGuard {
            avatar_gen: 5,
            account_gen: 2,
            id: 7,
        };
        assert!(guard.matches(5, 2, true, &[3, 7]));
        assert!(!guard.matches(5, 2, false, &[3, 7]));
        assert!(!guard.matches(6, 2, true, &[3, 7]));
        assert!(!guard.matches(5, 3, true, &[3, 7]));
        assert!(!guard.matches(5, 2, true, &[3]));
        assert!(!guard.matches(5, 2, true, &[]));

        let before = accounts_avatar_gen();
        bump_accounts_avatar_gen();
        assert_eq!(accounts_avatar_gen(), before.wrapping_add(1));
    }

    #[test]
    fn inactive_avatar_urls_skips_active_shared_and_empty_photos() {
        let make = |id: u64, photo: Option<&str>, is_active: bool| SignedInAccount {
            id,
            account: Some(Account {
                name: format!("User {id}"),
                handle: None,
                photo: photo.map(str::to_owned),
            }),
            page: None,
            is_active,
        };
        let accounts = vec![
            make(1, Some("https://yt3.ggpht.com/shared=s88-rj"), true),
            make(2, Some("https://yt3.ggpht.com/shared=s88-rj"), false),
            make(3, Some("https://yt3.ggpht.com/other-a=s88-rj"), false),
            make(4, Some(""), false),
            make(5, None, false),
            make(6, Some("https://yt3.ggpht.com/other-b=s88-rj"), false),
        ];
        assert_eq!(
            inactive_avatar_urls(&accounts, Some("https://yt3.ggpht.com/shared=s88-rj")),
            vec![
                "https://yt3.ggpht.com/other-a=s88-rj",
                "https://yt3.ggpht.com/other-b=s88-rj",
            ]
        );
        assert_eq!(
            inactive_avatar_urls(&accounts, None),
            vec![
                "https://yt3.ggpht.com/shared=s88-rj",
                "https://yt3.ggpht.com/other-a=s88-rj",
                "https://yt3.ggpht.com/other-b=s88-rj",
            ]
        );
    }

    #[test]
    fn refresh_matches_requires_generation_session_and_page_equality() {
        assert!(refresh_matches(3, 3, 7, Some(7), None, None));
        assert!(refresh_matches(3, 3, 7, Some(7), Some("111"), Some("111")));
        assert!(!refresh_matches(3, 4, 7, Some(7), None, None));
        assert!(!refresh_matches(3, 3, 7, Some(8), None, None));
        assert!(!refresh_matches(3, 3, 7, None, None, None));
        assert!(!refresh_matches(3, 3, 7, Some(7), None, Some("111")));
        assert!(!refresh_matches(3, 3, 7, Some(7), Some("111"), None));
        assert!(!refresh_matches(3, 3, 7, Some(7), Some("111"), Some("222")));
    }

    #[test]
    fn reload_on_expired_sign_out_targets_account_routes_only() {
        assert!(reload_on_expired_sign_out(&Route::Home));
        assert!(reload_on_expired_sign_out(&Route::HomeMood("chill".into())));
        assert!(reload_on_expired_sign_out(&Route::Library));
        assert!(reload_on_expired_sign_out(&Route::History));
        assert!(reload_on_expired_sign_out(&Route::Search("q".into(), None)));
        assert!(!reload_on_expired_sign_out(&Route::Explore));
        assert!(!reload_on_expired_sign_out(&Route::Downloads));
        assert!(!reload_on_expired_sign_out(&Route::Album("MPREb".into())));
    }

    #[test]
    fn target_channel_page_skips_stale_or_unchanged_choices() {
        let channel = |name: &str, page: Option<&str>| AccountChannel {
            account: Account {
                name: name.into(),
                handle: None,
                photo: None,
            },
            page: page.map(str::to_owned),
        };
        let cached = (
            42_u64,
            vec![
                channel("Own", None),
                channel("Brand A", Some("111")),
                channel("Brand B", Some("222")),
            ],
        );
        assert_eq!(target_channel_page(None, Some(42), None, 0), None);
        assert_eq!(target_channel_page(Some(&cached), Some(99), None, 1), None);
        assert_eq!(target_channel_page(Some(&cached), Some(42), None, 9), None);
        assert_eq!(target_channel_page(Some(&cached), Some(42), None, 0), None);
        assert_eq!(
            target_channel_page(Some(&cached), Some(42), Some("111"), 1),
            None
        );
        assert_eq!(
            target_channel_page(Some(&cached), Some(42), None, 1),
            Some(Some("111".into()))
        );
        assert_eq!(
            target_channel_page(Some(&cached), Some(42), Some("111"), 0),
            Some(None)
        );
        assert_eq!(
            target_channel_page(Some(&cached), Some(42), Some("111"), 2),
            Some(Some("222".into()))
        );
    }
}
