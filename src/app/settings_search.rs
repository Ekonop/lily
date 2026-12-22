//! Search over the rows Settings shows, in its language and in English.

use std::{rc::Rc, time::Duration};

use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, VecModel};

use super::{
    App,
    browse::row_search::{RowQuery, next_gen},
    preferences::cache_entries,
};
use crate::{
    AppWindow, SettingSearchResult, SettingsExtras, SettingsFocus,
    audio::Reverb,
    i18n::{self, tr, tr_noop},
};

const FOCUS_CLEAR_AFTER: Duration = Duration::from_secs(2);
/// Search words for each cache row, which all jump to All caches.
const CACHE_KEYWORDS: &str = "cache storage clear disk space";

#[derive(Debug, Clone, Copy, Default)]
struct SearchEnv {
    signed_in: bool,
    automix: bool,
    automix_models_present: bool,
    crossfade: bool,
    reverb_on: bool,
    has_local_folders: bool,
    animated_art_ready: bool,
    portable: bool,
    has_hotkeys: bool,
    has_channels: bool,
    has_caches: bool,
    history_paused: bool,
    lastfm_connected: bool,
    discord: bool,
    custom_proxy: bool,
}

struct SettingSpec {
    id: &'static str,
    tab: i32,
    /// English, shown through `i18n::text`.
    title: &'static str,
    keywords: &'static str,
    visible: fn(&SearchEnv) -> bool,
}

fn always(_: &SearchEnv) -> bool {
    true
}

/// The tab, or the Equaliser for tab -1, a hit is found in.
fn place_name(tab: i32) -> &'static str {
    match tab {
        0 => tr!("Playback"),
        1 => tr!("Sound"),
        2 => tr!("Library"),
        3 => tr!("Appearance"),
        4 => tr!("Account"),
        _ => tr!("Equaliser"),
    }
}

const SPECS: &[SettingSpec] = &[
    // Tab 0: Playback
    SettingSpec {
        id: "audio-quality",
        tab: 0,
        title: tr_noop!("Audio quality"),
        keywords: "bitrate kbps metered low normal high premium",
        visible: always,
    },
    SettingSpec {
        id: "speed",
        tab: 0,
        title: tr_noop!("Speed"),
        keywords: "tempo rate playback",
        visible: always,
    },
    SettingSpec {
        id: "automix",
        tab: 0,
        title: tr_noop!("Automix"),
        keywords: "dj blend transition transitions",
        visible: always,
    },
    SettingSpec {
        id: "automix-models",
        tab: 0,
        title: tr_noop!("Automix models"),
        keywords: "beat detection bpm vocals neural model automix transitions",
        visible: |env| env.automix || env.automix_models_present,
    },
    SettingSpec {
        id: "crossfade",
        tab: 0,
        title: tr_noop!("Crossfade"),
        keywords: "fade transition transitions",
        visible: |env| !env.automix,
    },
    SettingSpec {
        id: "crossfade-curve",
        tab: 0,
        title: tr_noop!("Crossfade curve"),
        keywords: "equal power linear smooth transitions",
        visible: |env| !env.automix && env.crossfade,
    },
    SettingSpec {
        id: "fade-on-skip",
        tab: 0,
        title: tr_noop!("Fade on skip"),
        keywords: "blend transitions",
        visible: always,
    },
    SettingSpec {
        id: "skip-silence",
        tab: 0,
        title: tr_noop!("Skip silence"),
        keywords: "trim quiet transitions",
        visible: always,
    },
    SettingSpec {
        id: "pause-on-unplug",
        tab: 0,
        title: tr_noop!("Pause when unplugged"),
        keywords: "headphones unplug disconnect pausing",
        visible: always,
    },
    SettingSpec {
        id: "avoid-queue-duplicates",
        tab: 0,
        title: tr_noop!("Avoid duplicates in the queue"),
        keywords: "queue play next add duplicate",
        visible: always,
    },
    SettingSpec {
        id: "tap-keeps-queue",
        tab: 0,
        title: tr_noop!("Clicking a song keeps the queue"),
        keywords: "tapping tap queue play next",
        visible: always,
    },
    SettingSpec {
        id: "autoplay",
        tab: 0,
        title: tr_noop!("Autoplay"),
        keywords: "radio similar music queue",
        visible: always,
    },
    SettingSpec {
        id: "radios",
        tab: 0,
        title: tr_noop!("Radios"),
        keywords: "radio autoplay length songs videos",
        visible: always,
    },
    SettingSpec {
        id: "sb-music-offtopic",
        tab: 0,
        title: tr_noop!("Non-music parts"),
        keywords: "SponsorBlock skip offtopic talking skits",
        visible: always,
    },
    SettingSpec {
        id: "sb-sponsor",
        tab: 0,
        title: tr_noop!("Sponsors"),
        keywords: "SponsorBlock skip sponsor ads promotion",
        visible: always,
    },
    SettingSpec {
        id: "sb-selfpromo",
        tab: 0,
        title: tr_noop!("Self-promotion"),
        keywords: "SponsorBlock skip selfpromo merch",
        visible: always,
    },
    SettingSpec {
        id: "sb-interaction",
        tab: 0,
        title: tr_noop!("Interaction reminders"),
        keywords: "SponsorBlock skip subscribe like",
        visible: always,
    },
    SettingSpec {
        id: "sb-intro",
        tab: 0,
        title: tr_noop!("Intros"),
        keywords: "SponsorBlock skip intro opening",
        visible: always,
    },
    SettingSpec {
        id: "sb-outro",
        tab: 0,
        title: tr_noop!("Outros"),
        keywords: "SponsorBlock skip outro credits",
        visible: always,
    },
    SettingSpec {
        id: "sb-about",
        tab: 0,
        title: tr_noop!("Parts from SponsorBlock"),
        keywords: "SponsorBlock skip about visit",
        visible: always,
    },
    SettingSpec {
        id: "blocked-artists",
        tab: 0,
        title: tr_noop!("Blocked artists"),
        keywords: "block unblock blocking",
        visible: always,
    },
    SettingSpec {
        id: "blocked-songs",
        tab: 0,
        title: tr_noop!("Blocked songs"),
        keywords: "block unblock blocking",
        visible: always,
    },
    SettingSpec {
        id: "hidden-listen-again",
        tab: 0,
        title: tr_noop!("Hidden from Listen again"),
        keywords: "speed dial home restore blocking",
        visible: always,
    },
    SettingSpec {
        id: "lossless",
        tab: 0,
        title: tr_noop!("Lossless"),
        keywords: "flac lossless monochrome quality audio",
        visible: always,
    },
    SettingSpec {
        id: "block-ai",
        tab: 0,
        title: tr_noop!("Block AI music"),
        keywords: "artificial intelligence generated blocking",
        visible: always,
    },
    SettingSpec {
        id: "explicit-filter",
        tab: 0,
        title: tr_noop!("Explicit songs"),
        keywords: "filter clean profanity skip hide blocking",
        visible: always,
    },
    // Tab 1: Sound (plus Equaliser sub-dialog via tab -1)
    SettingSpec {
        id: "output-device",
        tab: 1,
        title: tr_noop!("Output device"),
        keywords: "speakers headphones audio sound",
        visible: always,
    },
    SettingSpec {
        id: "normalise",
        tab: 1,
        title: tr_noop!("Normalise volume"),
        keywords: "normalize loudness level replaygain",
        visible: always,
    },
    SettingSpec {
        id: "equaliser",
        tab: 1,
        title: tr_noop!("Equaliser"),
        keywords: "equalizer eq bass treble bands preset",
        visible: always,
    },
    SettingSpec {
        id: "headphone-correction",
        tab: -1,
        title: tr_noop!("Headphone correction"),
        keywords: "autoeq earphones headphones eq",
        visible: always,
    },
    SettingSpec {
        id: "reverb",
        tab: 1,
        title: tr_noop!("Reverb"),
        keywords: "room hall cathedral space echo",
        visible: always,
    },
    SettingSpec {
        id: "reverb-mix",
        tab: 1,
        title: tr_noop!("Reverb mix"),
        keywords: "amount wet dry",
        visible: |env| env.reverb_on,
    },
    SettingSpec {
        id: "balance",
        tab: 1,
        title: tr_noop!("Balance"),
        keywords: "stereo left right pan",
        visible: always,
    },
    SettingSpec {
        id: "crossfeed",
        tab: 1,
        title: tr_noop!("Crossfeed"),
        keywords: "stereo headphones speakers",
        visible: always,
    },
    SettingSpec {
        id: "widen",
        tab: 1,
        title: tr_noop!("Wide stereo"),
        keywords: "stereo width spacious wide",
        visible: always,
    },
    SettingSpec {
        id: "mono",
        tab: 1,
        title: tr_noop!("Mono"),
        keywords: "stereo earbud single ear",
        visible: always,
    },
    // Tab 2: Library
    SettingSpec {
        id: "local-files",
        tab: 2,
        title: tr_noop!("Local files"),
        keywords: "music folders flac m4a mp3 offline",
        visible: always,
    },
    SettingSpec {
        id: "own-flacs",
        tab: 2,
        title: tr_noop!("Play your own audio files"),
        keywords: "flac m4a local lossless folders",
        visible: |env| env.has_local_folders,
    },
    SettingSpec {
        id: "audio-cache",
        tab: 2,
        title: tr_noop!("Audio cache"),
        keywords: "storage disk space clear offline",
        visible: always,
    },
    SettingSpec {
        id: "all-caches",
        tab: 2,
        title: tr_noop!("All caches"),
        keywords: "storage disk space clear cache",
        visible: |env| env.has_caches,
    },
    // Tab 3: Appearance
    SettingSpec {
        id: "theme",
        tab: 3,
        title: tr_noop!("Theme"),
        keywords: "dark light black system mode",
        visible: always,
    },
    SettingSpec {
        id: "accent",
        tab: 3,
        title: tr_noop!("Accent colour"),
        keywords: "color tint artwork swatch",
        visible: always,
    },
    SettingSpec {
        id: "animated-art",
        tab: 3,
        title: tr_noop!("Animated artwork"),
        keywords: "motion cover video canvas",
        visible: always,
    },
    SettingSpec {
        id: "spotify",
        tab: 3,
        title: "Spotify Canvas",
        keywords: "animated artwork clip motion",
        visible: |env| env.animated_art_ready,
    },
    SettingSpec {
        id: "rating-buttons",
        tab: 3,
        title: tr_noop!("Like and dislike buttons"),
        keywords: "rating thumbs player",
        visible: |env| env.signed_in,
    },
    SettingSpec {
        id: "skip-disliked",
        tab: 3,
        title: tr_noop!("Skip disliked songs"),
        keywords: "thumbs down player",
        visible: |env| env.signed_in,
    },
    SettingSpec {
        id: "lyrics-timing",
        tab: 3,
        title: tr_noop!("Lyrics timing"),
        keywords: "offset sync delay headphones",
        visible: always,
    },
    SettingSpec {
        id: "fill-censored-lyrics",
        tab: 3,
        title: tr_noop!("Fill in censored words"),
        keywords: "censored asterisks swear profanity lyrics uncensor",
        visible: always,
    },
    SettingSpec {
        id: "keep-screen-on",
        tab: 3,
        title: tr_noop!("Keep screen on"),
        keywords: "awake display sleep full player lyrics",
        visible: always,
    },
    SettingSpec {
        id: "start-page",
        tab: 3,
        title: tr_noop!("Start page"),
        keywords: "tab launch open home explore library history downloads local",
        visible: always,
    },
    SettingSpec {
        id: "albums-by-artist",
        tab: 3,
        title: tr_noop!("Albums first on artist pages"),
        keywords: "browsing order",
        visible: always,
    },
    SettingSpec {
        id: "library-layout",
        tab: 3,
        title: tr_noop!("Library layout"),
        keywords: "grid compact list browsing",
        visible: always,
    },
    SettingSpec {
        id: "hides-podcasts",
        tab: 3,
        title: tr_noop!("Hide podcasts"),
        keywords: "shows episodes browsing",
        visible: always,
    },
    SettingSpec {
        id: "shows-home-chips",
        tab: 3,
        title: tr_noop!("Mood pills on Home"),
        keywords: "chips filters",
        visible: |env| env.signed_in,
    },
    SettingSpec {
        id: "content-language",
        tab: 3,
        title: tr_noop!("Music language"),
        keywords: "content locale youtube",
        visible: always,
    },
    SettingSpec {
        id: "content-region",
        tab: 3,
        title: tr_noop!("Music region"),
        keywords: "country content locale charts",
        visible: always,
    },
    SettingSpec {
        id: "language",
        tab: 3,
        title: tr_noop!("Language"),
        keywords: "app locale translation",
        visible: always,
    },
    SettingSpec {
        id: "close-to-tray",
        tab: 3,
        title: tr_noop!("Close to the system tray"),
        keywords: "minimize background quit",
        visible: always,
    },
    SettingSpec {
        id: "launch-at-sign-in",
        tab: 3,
        title: tr_noop!("Open at sign-in"),
        keywords: "autostart startup boot windows",
        visible: always,
    },
    SettingSpec {
        id: "song-notifications",
        tab: 3,
        title: tr_noop!("Song notifications"),
        keywords: "toast alert popup",
        visible: |env| !env.portable,
    },
    SettingSpec {
        id: "resume-on-open",
        tab: 3,
        title: tr_noop!("Resume on open"),
        keywords: "startup continue playback",
        visible: always,
    },
    SettingSpec {
        id: "hotkeys",
        tab: 3,
        title: tr_noop!("Global shortcuts"),
        keywords: "hotkeys keybindings media keys",
        visible: |env| env.has_hotkeys,
    },
    // Tab 4: Account
    SettingSpec {
        id: "account",
        tab: 4,
        title: tr_noop!("Account"),
        keywords: "sign in sign out youtube google profile",
        visible: always,
    },
    SettingSpec {
        id: "channel",
        tab: 4,
        title: tr_noop!("Channel"),
        keywords: "brand youtube account switch",
        visible: |env| env.signed_in && env.has_channels,
    },
    SettingSpec {
        id: "add-account",
        tab: 4,
        title: tr_noop!("Add account"),
        keywords: "switch google login",
        visible: |env| env.signed_in,
    },
    SettingSpec {
        id: "history",
        tab: 4,
        title: tr_noop!("History"),
        keywords: "pause privacy incognito play counts listen again",
        visible: always,
    },
    SettingSpec {
        id: "youtube-history",
        tab: 4,
        title: tr_noop!("YouTube history"),
        keywords: "privacy incognito recommendations",
        visible: |env| env.signed_in && !env.history_paused,
    },
    SettingSpec {
        id: "lastfm",
        tab: 4,
        title: "Last.fm",
        keywords: "lastfm scrobble scrobbling",
        visible: always,
    },
    SettingSpec {
        id: "lastfm-love",
        tab: 4,
        title: tr_noop!("Love liked songs on Last.fm"),
        keywords: "lastfm scrobble scrobbling heart",
        visible: |env| env.lastfm_connected,
    },
    SettingSpec {
        id: "listenbrainz",
        tab: 4,
        title: "ListenBrainz",
        keywords: "scrobble scrobbling token",
        visible: always,
    },
    SettingSpec {
        id: "scrobble-after",
        tab: 4,
        title: tr_noop!("Scrobble after"),
        keywords: "scrobbling percent threshold lastfm listenbrainz",
        visible: always,
    },
    SettingSpec {
        id: "discord",
        tab: 4,
        title: tr_noop!("Discord Rich Presence"),
        keywords: "status activity",
        visible: always,
    },
    SettingSpec {
        id: "discord-display",
        tab: 4,
        title: tr_noop!("Status display"),
        keywords: "discord listening to song artist app",
        visible: |env| env.discord,
    },
    SettingSpec {
        id: "discord-show-paused",
        tab: 4,
        title: tr_noop!("Show when paused"),
        keywords: "discord status",
        visible: |env| env.discord,
    },
    SettingSpec {
        id: "discord-show-button",
        tab: 4,
        title: tr_noop!("Show YouTube Music button"),
        keywords: "discord link status",
        visible: |env| env.discord,
    },
    SettingSpec {
        id: "discord-hide-episodes",
        tab: 4,
        title: tr_noop!("Hide podcast episodes"),
        keywords: "discord status",
        visible: |env| env.discord,
    },
    SettingSpec {
        id: "proxy",
        tab: 4,
        title: tr_noop!("Proxy"),
        keywords: "vpn socks http network direct",
        visible: always,
    },
    SettingSpec {
        id: "proxy-address",
        tab: 4,
        title: tr_noop!("Proxy address"),
        keywords: "host port vpn socks network",
        visible: |env| env.custom_proxy,
    },
    SettingSpec {
        id: "backup",
        tab: 4,
        title: tr_noop!("Settings backup"),
        keywords: "back up restore export import json",
        visible: always,
    },
    SettingSpec {
        id: "updates",
        tab: 4,
        title: tr_noop!("Updates"),
        keywords: "update version check changelog",
        visible: always,
    },
    SettingSpec {
        id: "auto-download-updates",
        tab: 4,
        title: tr_noop!("Download updates automatically"),
        keywords: "updates background",
        visible: always,
    },
    SettingSpec {
        id: "self-test",
        tab: 4,
        title: tr_noop!("Is playback working?"),
        keywords: "self test diagnostics troubleshoot not playing",
        visible: always,
    },
    SettingSpec {
        id: "log",
        tab: 4,
        title: tr_noop!("Log"),
        keywords: "data folder problem bug report",
        visible: always,
    },
];

/// Each row's search text, `SPECS`' then the cache rows', shown and in English.
fn setting_texts() -> Vec<String> {
    let specs = SPECS
        .iter()
        .map(|spec| (i18n::text(spec.title), spec.title, spec.keywords));
    let caches = cache_entries()
        .into_iter()
        .map(|(shown, english)| (shown, english, CACHE_KEYWORDS));
    specs
        .chain(caches)
        .map(|(shown, english, keywords)| {
            if shown == english {
                format!("{shown}\n{keywords}")
            } else {
                format!("{shown}\n{english}\n{keywords}")
            }
        })
        .collect()
}

/// The rows `query` finds among those shown, given `setting_texts`' keys.
fn match_settings(query: &RowQuery, keys: &[String], env: &SearchEnv) -> Vec<SettingSearchResult> {
    let (spec_keys, cache_keys) = keys.split_at(SPECS.len());
    let mut results: Vec<SettingSearchResult> = SPECS
        .iter()
        .zip(spec_keys)
        .filter(|(spec, key)| (spec.visible)(env) && query.matches(key))
        .map(|(spec, _)| SettingSearchResult {
            id: spec.id.into(),
            title: i18n::text(spec.title).into(),
            place: place_name(spec.tab).into(),
            tab: spec.tab,
        })
        .collect();
    if env.has_caches {
        // Cache rows sit at the end of the Library tab, so their hits go there too.
        let at = results
            .iter()
            .position(|hit| hit.tab > 2)
            .unwrap_or(results.len());
        let caches = cache_entries()
            .into_iter()
            .zip(cache_keys)
            .filter(|(_, key)| query.matches(key))
            .map(|((shown, _), _)| SettingSearchResult {
                id: "all-caches".into(),
                title: shown.into(),
                place: place_name(2).into(),
                tab: 2,
            });
        results.splice(at..at, caches);
    }
    results
}

fn clear_settings_focus(ui: &AppWindow) {
    let focus = ui.global::<SettingsFocus>();
    if !focus.get_id().is_empty() {
        focus.set_id(SharedString::new());
    }
    focus.set_target_y(-1.0);
}

impl App {
    /// What decides which rows Settings shows now, read as its own conditions read it.
    fn search_env(&self, ui: &AppWindow) -> SearchEnv {
        let prefs = ui.global::<SettingsExtras>();
        let state = self.state.borrow();
        let settings = &state.settings;
        SearchEnv {
            signed_in: state.signed_in,
            automix: settings.automix,
            automix_models_present: prefs.get_automix_model_state() != 0,
            crossfade: settings.crossfade,
            reverb_on: settings.reverb != Reverb::Off,
            has_local_folders: !settings.local_folders.is_empty(),
            animated_art_ready: settings.animated_art && !ui.get_animated_art_open(),
            portable: prefs.get_portable(),
            has_hotkeys: prefs.get_hotkeys().row_count() > 0,
            has_channels: prefs.get_channel_names().row_count() > 1,
            has_caches: prefs.get_caches().row_count() > 0,
            history_paused: settings.history_paused,
            lastfm_connected: ui.get_lastfm_available() && !ui.get_lastfm_user().is_empty(),
            discord: settings.discord,
            custom_proxy: prefs.get_proxy_custom() || prefs.get_proxy_mode() == 2,
        }
    }

    pub(super) fn search_settings(self: &Rc<Self>, query: &str) {
        self.settings_focus_timer.stop();
        let generation = next_gen(&self.settings_search_gen);
        let ui = self.ui();
        clear_settings_focus(&ui);
        let prefs = ui.global::<SettingsExtras>();
        if prefs.get_search_query().as_str() != query {
            prefs.set_search_query(query.into());
        }
        if query.trim().is_empty() {
            prefs.set_search_pending(false);
            prefs.set_search_results(ModelRc::default());
            return;
        }
        prefs.set_search_pending(true);
        let query = query.to_owned();
        self.settings_keys(move |app, keys| {
            let Some(keys) = keys else {
                return app.show_setting_hits(generation, Vec::new());
            };
            app.row_query(&query, move |app, query| {
                let hits = query.map_or_else(Vec::new, |query| {
                    match_settings(&query, &keys, &app.search_env(&app.ui()))
                });
                app.show_setting_hits(generation, hits);
            });
        });
    }

    /// Settings rows' search keys, built on the first search and kept until Settings closes.
    fn settings_keys(
        self: &Rc<Self>,
        done: impl FnOnce(&Rc<Self>, Option<Rc<[String]>>) + 'static,
    ) {
        let kept = self.dialogs.borrow().settings_keys.clone();
        if kept.is_some() {
            return done(self, kept);
        }
        self.row_keys(setting_texts(), move |app, keys| {
            let keys: Option<Rc<[String]>> = keys.map(Rc::from);
            if app.ui().get_settings_open() {
                app.dialogs.borrow_mut().settings_keys.clone_from(&keys);
            }
            done(app, keys);
        });
    }

    fn show_setting_hits(&self, generation: u64, hits: Vec<SettingSearchResult>) {
        if self.settings_search_gen.get() != generation {
            return;
        }
        let ui = self.ui();
        let prefs = ui.global::<SettingsExtras>();
        prefs.set_search_pending(false);
        if ui.get_settings_open() {
            prefs.set_search_results(ModelRc::new(VecModel::from(hits)));
        }
    }

    /// Jumps to the picked row, scrolling once it is laid out, and fades its highlight.
    pub(super) fn pick_setting(self: &Rc<Self>, id: &str, tab: i32) {
        self.clear_settings_search();
        let ui = self.ui();
        if tab < 0 {
            ui.set_settings_open(false);
            ui.set_eq_open(true);
            return;
        }
        ui.set_settings_tab(tab);
        let focus = ui.global::<SettingsFocus>();
        focus.set_id(id.into());
        let weak = self.ui.clone();
        Timer::single_shot(Duration::ZERO, move || {
            if let Some(ui) = weak.upgrade() {
                let focus = ui.global::<SettingsFocus>();
                focus.set_seq(focus.get_seq().wrapping_add(1));
            }
        });
        let expected = id.to_owned();
        self.after(&self.settings_focus_timer, FOCUS_CLEAR_AFTER, move |app| {
            let ui = app.ui();
            let focus = ui.global::<SettingsFocus>();
            if focus.get_id().as_str() == expected {
                focus.set_id(SharedString::new());
            }
        });
    }

    /// Empties the search, dropping its keys too once Settings has closed.
    pub(super) fn clear_settings_search(&self) {
        self.settings_focus_timer.stop();
        next_gen(&self.settings_search_gen);
        let ui = self.ui();
        if !ui.get_settings_open() {
            self.dialogs.borrow_mut().settings_keys = None;
        }
        let prefs = ui.global::<SettingsExtras>();
        if !prefs.get_search_query().is_empty() {
            prefs.set_search_query(SharedString::new());
        }
        prefs.set_search_pending(false);
        prefs.set_search_results(ModelRc::default());
        clear_settings_focus(&ui);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::app::browse::row_search::keys_for;

    fn all_visible_env() -> SearchEnv {
        SearchEnv {
            signed_in: true,
            automix: false,
            automix_models_present: true,
            crossfade: true,
            reverb_on: true,
            has_local_folders: true,
            animated_art_ready: true,
            portable: false,
            has_hotkeys: true,
            has_channels: true,
            has_caches: true,
            history_paused: false,
            lastfm_connected: true,
            discord: true,
            custom_proxy: true,
        }
    }

    fn hits(query: &str, env: &SearchEnv) -> Vec<SettingSearchResult> {
        let keys = keys_for(&setting_texts());
        RowQuery::new(query).map_or_else(Vec::new, |query| match_settings(&query, &keys, env))
    }

    fn hit_ids(query: &str, env: &SearchEnv) -> Vec<String> {
        hits(query, env)
            .into_iter()
            .map(|r| r.id.to_string())
            .collect()
    }

    #[test]
    fn specs_match_the_rows_settings_marks() {
        let slint = include_str!("../../ui/dialogs/settings.slint");
        let marked: HashSet<&str> = slint
            .lines()
            .filter_map(|line| line.trim().strip_prefix("setting-id:"))
            .flat_map(|value| value.split('"').skip(1).step_by(2))
            .filter(|id| !id.is_empty())
            .collect();
        let mut seen = HashSet::new();
        for spec in SPECS {
            assert!(seen.insert(spec.id), "duplicate setting id: {}", spec.id);
            // Tab -1 is the Equaliser dialog, not a Settings tab.
            assert!((-1..=4).contains(&spec.tab), "bad tab for {}", spec.id);
            if spec.tab >= 0 {
                assert!(
                    marked.contains(spec.id),
                    "{} marks no Settings row",
                    spec.id
                );
            }
        }
        for id in marked {
            assert!(seen.contains(id), "Settings row {id} has no spec");
        }
    }

    #[test]
    fn empty_or_whitespace_query_returns_no_results() {
        let env = all_visible_env();
        assert!(hits("", &env).is_empty());
        assert!(hits("   \t\n ", &env).is_empty());
    }

    #[test]
    fn english_synonyms_match_expected_settings() {
        let env = all_visible_env();
        let eq = hit_ids("EQ", &env);
        assert!(eq.contains(&"equaliser".to_owned()));
        assert!(eq.contains(&"headphone-correction".to_owned()));
        assert!(hit_ids("VPN", &env).contains(&"proxy".to_owned()));
        let scrobble = hit_ids("scrobble", &env);
        assert!(scrobble.contains(&"lastfm".to_owned()));
        assert!(scrobble.contains(&"listenbrainz".to_owned()));
        assert!(scrobble.contains(&"scrobble-after".to_owned()));
        assert!(hit_ids("export", &env).contains(&"backup".to_owned()));
        assert!(hit_ids("import", &env).contains(&"backup".to_owned()));
        assert!(hit_ids("censored", &env).contains(&"fill-censored-lyrics".to_owned()));
        assert!(hit_ids("queue duplicates", &env).contains(&"avoid-queue-duplicates".to_owned()));
        assert!(hit_ids("listen again", &env).contains(&"hidden-listen-again".to_owned()));
        assert!(hit_ids("screen awake", &env).contains(&"keep-screen-on".to_owned()));
        assert!(hit_ids("saved pages", &env).contains(&"all-caches".to_owned()));
        // Cache hits sit with the Library rows, before later tabs' hits.
        let storage = hits("storage", &env);
        let first_cache = storage.iter().position(|r| r.title == "Saved pages");
        let first_later = storage.iter().position(|r| r.tab > 2);
        assert!(first_cache.is_some() && first_later.is_none_or(|at| first_cache < Some(at)));
    }

    #[test]
    fn visibility_filtering_hides_inactive_and_unavailable_rows() {
        let mut env = all_visible_env();
        env.lastfm_connected = false;
        assert!(!hit_ids("love lastfm", &env).contains(&"lastfm-love".to_owned()));
        env.lastfm_connected = true;
        assert!(hit_ids("love lastfm", &env).contains(&"lastfm-love".to_owned()));

        env.discord = false;
        let discord_off = hit_ids("discord", &env);
        assert!(discord_off.contains(&"discord".to_owned()));
        for sub in [
            "discord-display",
            "discord-show-paused",
            "discord-show-button",
            "discord-hide-episodes",
        ] {
            assert!(!discord_off.contains(&sub.to_owned()), "{sub} leaked");
        }
        env.discord = true;
        let discord_on = hit_ids("discord", &env);
        assert!(discord_on.contains(&"discord-display".to_owned()));
        assert!(discord_on.contains(&"discord-hide-episodes".to_owned()));

        env.signed_in = false;
        assert!(!hit_ids("youtube history", &env).contains(&"youtube-history".to_owned()));
        assert!(!hit_ids("add account", &env).contains(&"add-account".to_owned()));
        assert!(!hit_ids("channel", &env).contains(&"channel".to_owned()));
        assert!(!hit_ids("skip disliked", &env).contains(&"skip-disliked".to_owned()));
        assert!(!hit_ids("mood pills", &env).contains(&"shows-home-chips".to_owned()));

        env.signed_in = true;
        assert!(hit_ids("mood pills", &env).contains(&"shows-home-chips".to_owned()));
        env.history_paused = true;
        assert!(!hit_ids("youtube history", &env).contains(&"youtube-history".to_owned()));
        env.has_channels = false;
        assert!(!hit_ids("channel", &env).contains(&"channel".to_owned()));
        assert!(hit_ids("add account", &env).contains(&"add-account".to_owned()));

        env.automix = true;
        env.automix_models_present = false;
        assert!(hit_ids("beat detection", &env).contains(&"automix-models".to_owned()));
        assert!(!hit_ids("crossfade", &env).contains(&"crossfade".to_owned()));
        assert!(!hit_ids("crossfade curve", &env).contains(&"crossfade-curve".to_owned()));

        env.automix = false;
        env.crossfade = false;
        assert!(!hit_ids("beat detection", &env).contains(&"automix-models".to_owned()));
        assert!(hit_ids("crossfade", &env).contains(&"crossfade".to_owned()));
        assert!(!hit_ids("crossfade curve", &env).contains(&"crossfade-curve".to_owned()));

        env.reverb_on = false;
        assert!(!hit_ids("reverb mix", &env).contains(&"reverb-mix".to_owned()));
        env.has_local_folders = false;
        assert!(!hit_ids("flac", &env).contains(&"own-flacs".to_owned()));
        env.portable = true;
        assert!(!hit_ids("notifications", &env).contains(&"song-notifications".to_owned()));
        env.has_hotkeys = false;
        assert!(!hit_ids("hotkeys", &env).contains(&"hotkeys".to_owned()));
        env.custom_proxy = false;
        assert!(!hit_ids("proxy address", &env).contains(&"proxy-address".to_owned()));
        env.animated_art_ready = false;
        assert!(!hit_ids("spotify canvas", &env).contains(&"spotify".to_owned()));
        env.has_caches = false;
        assert!(hit_ids("storage", &env).iter().all(|id| id != "all-caches"));
    }
}
