//! Settings as the window shows and changes them: the theme and accent, the
//! music folders, the output device, the proxy and backups.

use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex, PoisonError, atomic::Ordering},
};

use slint::{
    ComponentHandle, Model, ModelRc, SharedString, VecModel,
    winit_030::{WinitWindowAccessor, winit},
};

use super::{App, SPEEDS, opaque, s, updates::up_to_date_status};
use crate::{
    Api as ApiGlobal, AppWindow, CacheItem, LocaleOption, LocalePicker, LyricsExtras,
    SettingsExtras, Theme,
    api::{ContentLocale, Route, SearchKind},
    audio_cache::AudioCache,
    http::ProxyChoice,
    i18n::{self, tr, trn},
    images, local,
    platform::{
        file_dialog::{self, Pick},
        network,
    },
    settings::{
        self, AUDIO_CACHE_MB, Accent, BackupSection, Blocked, CROSSFADE_SECS, DiscordDisplay,
        LibraryLayout, Look, LyricsTranslation, PLAY_COUNT_SECS, Quality, RADIO_MINUTES,
        SCROBBLE_PERCENTS, Settings,
    },
    sponsorblock::{self, SegmentCategory},
};

impl App {
    pub(super) fn apply_settings_to_ui(&self, ui: &AppWindow) {
        let state = self.state.borrow();
        let settings = &state.settings;
        ui.set_volume(settings.volume);
        ui.set_muted(settings.muted);
        ui.set_shuffle(settings.shuffle);
        ui.set_smart_shuffle(settings.smart_shuffle);
        ui.set_repeat_mode(settings.repeat);
        self.show_media_modes();
        ui.set_normalise(settings.normalise.index());
        ui.set_discord(settings.discord);
        ui.set_discord_display(settings.discord_display.index());
        ui.set_discord_show_paused(settings.discord_show_paused);
        ui.set_discord_show_button(settings.discord_show_button);
        ui.set_discord_hide_episodes(settings.discord_hide_episodes);
        let extras = ui.global::<LyricsExtras>();
        extras.set_translate(settings.lyrics_translation.is_on());
        extras.set_translate_only(settings.lyrics_translation == LyricsTranslation::Only);
        extras.set_romanise(settings.lyrics_romanisation);
        ui.set_autoplay(settings.autoplay);
        ui.set_radio_length(
            (RADIO_MINUTES.iter())
                .position(|&m| m == settings.radio_max_minutes)
                .map_or(0, |i| i as i32),
        );
        ui.set_radio_songs_only(settings.radio_songs_only);
        ui.set_youtube_history(settings.youtube_history);
        ui.set_history_paused(settings.history_paused);
        ui.set_play_counts_after(
            (PLAY_COUNT_SECS.iter())
                .position(|&s| s == settings.play_counts_after)
                .unwrap_or_default() as i32,
        );
        ui.set_rating_buttons(settings.rating_buttons);
        ui.set_show_time_left(settings.show_time_left);
        ui.set_quality(settings.quality.index());
        // 0 for the same, then each quality.
        ui.set_metered_quality(settings.metered_quality.map_or(0, |q| q.index() + 1));
        ui.set_crossfade(settings.crossfade);
        ui.set_crossfade_secs(
            CROSSFADE_SECS
                .iter()
                .position(|&s| s == settings.crossfade_secs)
                .map_or(-1, |i| i as i32),
        );
        ui.set_automix(settings.automix);
        ui.set_fade_on_skip(settings.fade_on_skip);
        ui.set_pause_on_unplug(settings.pause_on_unplug);
        ui.set_own_flacs(settings.own_flacs);
        ui.set_speed(
            SPEEDS
                .iter()
                .position(|&s| s == settings.speed)
                .map_or(-1, |i| i as i32),
        );
        ui.set_audio_cache_size(
            AUDIO_CACHE_MB
                .iter()
                .position(|&mb| mb == settings.audio_cache_mb)
                .map_or(-1, |i| i as i32),
        );
        ui.set_close_to_tray(settings.close_to_tray);
        ui.set_albums_by_artist(settings.albums_by_artist);
        ui.set_sidebar_collapsed(settings.sidebar_collapsed);
        ui.set_check_updates(settings.check_updates);
        ui.set_equaliser(settings.equaliser);
        let (preset, preset_name) = matching_eq_preset(settings);
        ui.set_eq_preset(preset.map_or(-1, |i| i as i32));
        ui.set_eq_preset_name(s(preset_name));
        for (band, &db) in settings.equaliser_gains.iter().enumerate() {
            self.eq_gains.set_row_data(band, db);
        }
        ui.set_mono(settings.mono);
        ui.set_balance(settings.balance);
        ui.set_reverb(settings.reverb.index());
        ui.set_accent_choice(settings.accent.index());
        ui.set_look_choice(settings.look.index());
        ui.set_language_choice(crate::i18n::choice(&settings.language) as i32);

        let prefs = ui.global::<SettingsExtras>();
        prefs.set_skip_silence(settings.skip_silence);
        prefs.set_skip_disliked(settings.skip_disliked);
        prefs.set_crossfeed(settings.crossfeed.index());
        prefs.set_reverb_mix(settings.reverb_mix);
        prefs.set_lyrics_offset(settings.lyrics_offset.into());
        prefs.set_max_lyrics_offset(crate::settings::MAX_LYRICS_OFFSET.into());
        prefs.set_fill_censored_lyrics(settings.fill_censored_lyrics);
        prefs.set_avoid_queue_duplicates(settings.avoid_queue_duplicates);
        prefs.set_tap_keeps_queue(settings.tap_keeps_queue);
        prefs.set_start_page(settings.start_page.index());
        prefs.set_keep_screen_on(settings.keep_screen_on.index());
        prefs.set_lastfm_love(settings.lastfm_love);
        prefs.set_scrobble_percent(
            SCROBBLE_PERCENTS
                .iter()
                .position(|&p| p == settings.scrobble_percent)
                .unwrap_or(0) as i32,
        );
        prefs.set_auto_download_updates(settings.auto_download_updates);
        prefs.set_resume_on_open(settings.resume_on_open);
        prefs.set_sponsor_music_offtopic(
            settings
                .sponsor_block
                .contains(&SegmentCategory::MusicOfftopic),
        );
        prefs.set_sponsor_sponsor(settings.sponsor_block.contains(&SegmentCategory::Sponsor));
        prefs.set_sponsor_selfpromo(settings.sponsor_block.contains(&SegmentCategory::Selfpromo));
        prefs.set_sponsor_interaction(
            settings
                .sponsor_block
                .contains(&SegmentCategory::Interaction),
        );
        prefs.set_sponsor_intro(settings.sponsor_block.contains(&SegmentCategory::Intro));
        prefs.set_sponsor_outro(settings.sponsor_block.contains(&SegmentCategory::Outro));
        prefs.set_content_language_label(
            settings
                .content_language
                .as_deref()
                .map(i18n::content_language_name)
                .unwrap_or_else(|| tr!("Follow app language").to_owned())
                .into(),
        );
        prefs.set_content_region_label(
            settings
                .content_region
                .as_deref()
                .map(i18n::content_region_name)
                .unwrap_or_else(|| tr!("Follow Windows").to_owned())
                .into(),
        );
        prefs.set_library_layout(settings.library_layout.index());
        prefs.set_hides_podcasts(settings.hides_podcasts);
        prefs.set_shows_home_chips(settings.shows_home_chips);
        prefs.set_explicit_filter(settings.explicit_filter.index());
        prefs.set_crossfade_curve(settings.crossfade_curve.index());
        prefs.set_song_notifications(settings.song_notifications);
        prefs.set_portable(crate::update::kind() == crate::update::Kind::Portable);
        drop(state);
        self.refresh_stats();
    }

    /// Lists the music folders, and lets their files be read; run as they change.
    pub(super) fn show_folders(&self) {
        let folders = &self.state.borrow().settings.local_folders;
        crate::local::set_folders(folders);
        self.watcher.take();
        let ui = self.ui.clone();
        *self.watcher.borrow_mut() = local::watch(folders, move || {
            let _ = ui.upgrade_in_event_loop(|ui| ui.invoke_local_files_changed());
        });
        let names: Vec<SharedString> = folders.iter().map(|f| s(f.to_string_lossy())).collect();
        self.ui()
            .set_local_folders(ModelRc::new(VecModel::from(names)));
    }

    /// Colours the window and its title bar. Run only where the look changes,
    /// as it makes Windows restyle the window; the accent alone goes through
    /// `apply_accent`.
    pub(super) fn apply_theme(&self, ui: &AppWindow) {
        let look = self.state.borrow().settings.look.shown();
        ui.global::<Theme>().set_look(look.index());
        self.apply_accent(ui);
        let light = look == Look::Light;
        // Windows draws the title bar. Until the native window exists this
        // does nothing, and `attach_window` applies the theme again.
        ui.window().with_winit_window(|window| {
            window.set_theme(Some(if light {
                winit::window::Theme::Light
            } else {
                winit::window::Theme::Dark
            }));
        });
    }

    /// Run as Windows' settings change, often and in bursts, so it restyles
    /// only when the system look or accent moved.
    pub(super) fn follow_system_look(&self) {
        let ui = self.ui();
        let (look, accent) = {
            let settings = &self.state.borrow().settings;
            (settings.look, settings.accent)
        };
        if look == Look::System && look.shown().index() != ui.global::<Theme>().get_look() {
            self.apply_theme(&ui);
        }
        // The Windows swatch holds the last colour seen, so a burst recolours once.
        let accents = ui.get_accents();
        let at = Accent::Windows.index() as usize;
        if let (Some(rgb), Some(mut choice)) = (Accent::Windows.rgb(), accents.row_data(at))
            && choice.colour != opaque(rgb)
        {
            choice.colour = opaque(rgb);
            accents.set_row_data(at, choice);
            if accent == Accent::Windows {
                self.apply_accent(&ui);
            }
        }
    }

    /// Sets the accent alone, which leaves the title bar as it is.
    pub(super) fn apply_accent(&self, ui: &AppWindow) {
        let state = self.state.borrow();
        let settings = &state.settings;
        let accent = settings
            .accent
            .rgb()
            .map(opaque)
            .or(state.artwork_accent)
            .unwrap_or_else(|| opaque(settings::LILY));
        let theme = ui.global::<Theme>();
        theme.set_accent(images::readable(accent, theme.get_light()));
        drop(state);
        self.theme_mini();
    }

    /// Keeps the playing artwork's colour, recolouring the window only when
    /// the accent follows the artwork and the colour changed.
    pub(super) fn set_artwork_accent(&self, accent: Option<slint::Color>) {
        let recolour = {
            let mut state = self.state.borrow_mut();
            let changed = state.artwork_accent != accent;
            state.artwork_accent = accent;
            changed && state.settings.accent == Accent::Artwork
        };
        if recolour {
            self.apply_accent(&self.ui());
        }
    }

    pub(super) fn update_settings(&self, change: impl FnOnce(&mut Settings)) {
        self.settings_dirty.set(true);
        change(&mut self.state.borrow_mut().settings);
        if !self.restoring.get() {
            self.save_settings_async();
        }
        self.apply_settings_to_ui(&self.ui());
    }

    /// A copy taken here, written off the UI thread in ticket order.
    pub(super) fn save_settings_async(&self) {
        let snapshot = self.state.borrow().settings.clone();
        self.saved_volume.set((snapshot.volume, snapshot.muted));
        let ticket = settings::SETTINGS_SAVES.ticket();
        self.settings_pending_ticket.set(ticket);
        self.settings_dirty.set(false);
        let saved_ticket = Arc::clone(&self.settings_saved_ticket);
        self.rt.spawn_blocking(move || {
            // A failed write leaves the ticket pending, so exit saves again.
            if snapshot.save_ticket(ticket) {
                saved_ticket.fetch_max(ticket, Ordering::Release);
            }
        });
    }

    /// Drops transient caches once the Settings dialog closes.
    pub(super) fn on_settings_closed(&self) {
        if !self.ui().get_hp_open() {
            crate::autoeq::trim_cache();
        }
    }

    /// Updates a single slider value during a drag without rewriting all Settings UI properties.
    pub(super) fn slide<T: PartialEq + Copy>(
        self: &Rc<Self>,
        value: T,
        done: bool,
        field: impl FnOnce(&mut Settings) -> &mut T,
        update_ui: impl FnOnce(&AppWindow, T),
        apply: impl FnOnce(&Rc<Self>, T),
    ) {
        let changed = {
            let mut state = self.state.borrow_mut();
            let slot = field(&mut state.settings);
            let diff = *slot != value;
            if !done && !diff {
                return;
            }
            *slot = value;
            diff
        };
        self.settings_dirty.set(true);
        if done && !self.restoring.get() {
            self.save_settings_async();
        }
        if changed {
            update_ui(&self.ui(), value);
            apply(self, value);
        }
    }

    pub(super) fn change_equaliser(&self, change: impl FnOnce(&mut Settings)) {
        self.update_settings(change);
        self.apply_equaliser();
    }

    /// Updates one EQ band during a drag without running the full 65-property `apply_settings_to_ui`.
    pub(super) fn set_eq_band(self: &Rc<Self>, band: usize, db: f32, save: bool) {
        if band >= self.state.borrow().settings.equaliser_gains.len() {
            return;
        }
        self.slide(
            db,
            save,
            move |s| &mut s.equaliser_gains[band],
            |_, _| {},
            move |app, db| {
                app.eq_gains.set_row_data(band, db);
                let ui = app.ui();
                let state = app.state.borrow();
                let (preset, preset_name) = matching_eq_preset(&state.settings);
                ui.set_eq_preset(preset.map_or(-1, |i| i as i32));
                ui.set_eq_preset_name(s(preset_name));
                drop(state);
                app.apply_equaliser();
            },
        );
    }

    /// Lists the user's own presets, after the built-in ones; run as they change.
    pub(super) fn show_eq_presets(&self) {
        let names: Vec<SharedString> = (self.state.borrow().settings.equaliser_presets.iter())
            .map(|p| s(&p.name))
            .collect();
        self.ui().set_eq_own(ModelRc::new(VecModel::from(names)));
    }

    /// Saves the bands under `name`, refusing a new one once the list is full.
    pub(super) fn save_eq_preset(self: &Rc<Self>, name: &str) {
        if name.trim().is_empty() {
            self.toast(tr!("A preset needs a name"));
        } else if self.state.borrow_mut().settings.save_eq_preset(name) {
            self.update_settings(|_| {});
            self.show_eq_presets();
        } else {
            self.toast(trn!(
                "You can keep {n} preset. Delete one to save another.",
                "You can keep {n} presets. Delete one to save another.",
                settings::MAX_EQ_PRESETS as u64
            ));
        }
    }

    /// Deletes the user's own preset at `index`.
    pub(super) fn delete_eq_preset(&self, index: usize) {
        if index < self.state.borrow().settings.equaliser_presets.len() {
            self.update_settings(|s| {
                s.equaliser_presets.remove(index);
            });
            self.show_eq_presets();
        }
    }

    /// Probed on a thread of their own, as cpal sets up COM on it.
    pub(super) fn list_output_devices(self: &Rc<Self>) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let _ = tx.send(crate::audio::output_devices());
        });
        self.spawn(
            async move { rx.await.unwrap_or_default() },
            |app, (devices, default)| {
                *app.output_devices.borrow_mut() = devices;
                *app.default_output.borrow_mut() = default;
                app.show_output_device();
                app.output_changed();
            },
        );
    }

    pub(super) fn show_output_device(&self) {
        let ui = self.ui();
        let devices = self.output_devices.borrow();
        let chosen = &self.state.borrow().settings.output_device;
        let current = chosen.as_ref().map_or(Some(0), |chosen| {
            devices
                .iter()
                .position(|(id, _)| *id == chosen.id)
                .map(|i| i + 1)
        });
        let detail = match chosen {
            None => tr!("Follows the default in Windows.").to_owned(),
            // Plugged in, or not listed yet.
            Some(chosen) if current.is_some() || devices.is_empty() => chosen.name.clone(),
            Some(chosen) => tr!(
                "{} isn't plugged in, so the default plays until it is.",
                chosen.name
            ),
        };
        let names: Vec<SharedString> = std::iter::once(s(tr!("System default")))
            .chain(devices.iter().map(|(_, name)| s(name)))
            .collect();
        ui.set_output_devices(ModelRc::new(VecModel::from(names)));
        ui.set_output_device(current.map_or(-1, |i| i as i32));
        ui.set_output_detail(detail.into());
    }

    /// Measures Storage's caches off the UI thread, once `tidy` (a prune or
    /// a clear) has run there.
    pub(super) fn show_storage(self: &Rc<Self>, tidy: impl FnOnce() + Send + 'static) {
        // One at a time, numbered, so a look never measures halfway through a clear.
        static RUNS: Mutex<u64> = Mutex::new(0);
        let measure = self.rt.spawn_blocking(|| {
            let mut run = RUNS.lock().unwrap_or_else(PoisonError::into_inner);
            tidy();
            *run += 1;
            (
                *run,
                AudioCache::default().size(),
                Cache::ALL.map(Cache::size),
            )
        });
        self.spawn(measure, |app, sizes| {
            let Ok((run, audio, sizes)) = sizes else {
                return;
            };
            if run <= app.storage_shown.get() {
                return;
            }
            app.storage_shown.set(run);
            let ui = app.ui();
            let detail = tr!(
                "{} of songs played lately, kept so they play again without the network.",
                size_text(audio)
            );
            ui.set_audio_cache_detail(detail.into());
            let rows: Vec<CacheItem> = (Cache::ALL.iter().zip(sizes))
                .map(|(cache, size)| CacheItem {
                    name: cache.name().into(),
                    size: size_text(size).into(),
                })
                .collect();
            let prefs = ui.global::<SettingsExtras>();
            prefs.set_caches(ModelRc::new(VecModel::from(rows)));
            prefs.set_caches_total(size_text(audio + sizes.iter().sum::<u64>()).into());
        });
    }

    /// Clears the cache Storage lists at `index`, or every one for -1.
    pub(super) fn clear_cache(self: &Rc<Self>, index: i32) {
        let cache = usize::try_from(index).ok().and_then(|i| Cache::ALL.get(i));
        // Else songs played lately would still show the cleared lyrics.
        if index == -1 || matches!(cache, Some(Cache::Lyrics)) {
            self.state.borrow_mut().lyrics.forget_cached();
        }
        if index == -1 {
            self.show_storage(|| {
                AudioCache::default().clear();
                Cache::ALL.into_iter().for_each(Cache::clear);
            });
        } else if let Some(&cache) = cache {
            self.show_storage(move || cache.clear());
        }
    }

    /// Keeps as much as Settings lists at `index`, pruning to it at once.
    pub(super) fn set_audio_cache(self: &Rc<Self>, index: usize) {
        let Some(&mb) = AUDIO_CACHE_MB.get(index) else {
            return;
        };
        self.update_settings(|s| s.audio_cache_mb = mb);
        self.audio_cache_changed(mb);
    }

    fn audio_cache_changed(self: &Rc<Self>, mb: u32) {
        crate::audio_cache::set_budget(settings::mb_bytes(mb));
        self.show_storage(|| AudioCache::default().prune());
    }

    pub(super) fn set_discord_display(&self, index: i32) {
        let display = DiscordDisplay::from_index(index);
        if self.state.borrow().settings.discord_display == display {
            return;
        }
        self.update_settings(|s| s.discord_display = display);
        self.update_presence();
    }

    pub(super) fn set_discord_show_paused(&self, on: bool) {
        if self.state.borrow().settings.discord_show_paused == on {
            return;
        }
        self.update_settings(|s| s.discord_show_paused = on);
        self.update_presence();
    }

    pub(super) fn set_discord_show_button(&self, on: bool) {
        if self.state.borrow().settings.discord_show_button == on {
            return;
        }
        self.update_settings(|s| s.discord_show_button = on);
        self.update_presence();
    }

    pub(super) fn set_discord_hide_episodes(&self, on: bool) {
        if self.state.borrow().settings.discord_hide_episodes == on {
            return;
        }
        self.update_settings(|s| s.discord_hide_episodes = on);
        self.update_presence();
    }

    pub(super) fn set_check_updates(self: &Rc<Self>, on: bool) {
        self.update_settings(|s| s.check_updates = on);
        self.ui().set_update_status(up_to_date_status(on).into());
        if on {
            self.check_for_update_now();
        }
    }

    /// Drops streams resolved at the old quality; the playing song carries on.
    pub(super) fn quality_changed(self: &Rc<Self>) {
        let high = {
            let mut state = self.state.borrow_mut();
            let playback = &mut state.playback;
            playback.prefetched.clear();
            playback.playing = None;
            playback.forget_queued();
            state.settings.quality_now(network::metered) == Quality::High
        };
        if high {
            // Switching back to High lets a backed-off account recheck Premium at once.
            self.premium.clear_recheck();
        }
        self.player.clear_next();
    }

    /// Runs `work` on the dialog's thread with the path picked, then `done`
    /// here with its answer.
    pub(super) fn pick<T: Send + 'static>(
        self: &Rc<Self>,
        kind: Pick,
        work: impl FnOnce(PathBuf) -> T + Send + 'static,
        done: impl FnOnce(&Rc<Self>, T) + 'static,
    ) {
        let Some(owner) = self.main_hwnd() else {
            return;
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        file_dialog::pick(owner as isize, kind, move |path| {
            let _ = tx.send(path.map(work));
        });
        let app = Rc::clone(self);
        let _ = slint::spawn_local(async move {
            if let Ok(Some(answer)) = rx.await {
                done(&app, answer);
            }
        });
    }

    /// Runs `work` on the dialog's thread with the picked files, skipping `done` on cancel.
    pub(super) fn pick_many<T: Send + 'static>(
        self: &Rc<Self>,
        kind: Pick,
        work: impl FnOnce(Vec<PathBuf>) -> T + Send + 'static,
        done: impl FnOnce(&Rc<Self>, T) + 'static,
    ) {
        let Some(owner) = self.main_hwnd() else {
            return;
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        file_dialog::pick_many(owner as isize, kind, move |paths| {
            let answer = (!paths.is_empty()).then(|| work(paths));
            let _ = tx.send(answer);
        });
        let app = Rc::clone(self);
        let _ = slint::spawn_local(async move {
            if let Ok(Some(answer)) = rx.await {
                done(&app, answer);
            }
        });
    }

    pub(super) fn open_sponsorblock() {
        if let Ok(url) = reqwest::Url::parse(sponsorblock::SITE_URL) {
            crate::http::open_in_browser(&url);
        }
    }

    pub(super) fn open_locale_picker(&self, region: bool) {
        let ui = self.ui();
        let picker = ui.global::<LocalePicker>();
        picker.set_region(region);
        picker.set_title(
            if region {
                tr!("Music region")
            } else {
                tr!("Music language")
            }
            .into(),
        );
        picker.set_placeholder(
            if region {
                tr!("Search regions")
            } else {
                tr!("Search languages")
            }
            .into(),
        );
        picker.set_empty_note(SharedString::new());
        picker.set_open(true);
        self.search_locale("");
    }

    pub(super) fn search_locale(&self, query: &str) {
        let ui = self.ui();
        let picker = ui.global::<LocalePicker>();
        let region = picker.get_region();
        let current = {
            let settings = &self.state.borrow().settings;
            if region {
                settings.content_region.clone()
            } else {
                settings.content_language.clone()
            }
        };
        let options = locale_options(region, current.as_deref(), query);
        let trimmed = query.trim();
        let note = if options.is_empty() && !trimmed.is_empty() {
            if region {
                tr!("No regions match “{}”.", trimmed)
            } else {
                tr!("No languages match “{}”.", trimmed)
            }
        } else {
            String::new()
        };
        picker.set_empty_note(note.into());
        picker.set_options(ModelRc::new(VecModel::from(options)));
    }

    pub(super) fn pick_locale(self: &Rc<Self>, code: &str) {
        let ui = self.ui();
        let region = ui.global::<LocalePicker>().get_region();
        self.close_locale_picker();
        let picked = if code.is_empty() {
            None
        } else if (region && i18n::is_valid_content_region(code))
            || (!region && i18n::is_valid_content_language(code))
        {
            Some(code.to_owned())
        } else {
            return;
        };
        let changed = {
            let settings = &self.state.borrow().settings;
            if region {
                settings.content_region != picked
            } else {
                settings.content_language != picked
            }
        };
        if !changed {
            return;
        }
        self.update_settings(|s| {
            if region {
                s.content_region = picked;
            } else {
                s.content_language = picked;
            }
        });
        self.apply_content_locale();
    }

    pub(super) fn close_locale_picker(&self) {
        let ui = self.ui();
        let picker = ui.global::<LocalePicker>();
        picker.set_open(false);
        picker.set_options(ModelRc::default());
        picker.set_empty_note(SharedString::new());
    }

    /// Reloads only once the old locale's caches are off the disk, so none come back.
    pub(super) fn apply_content_locale(self: &Rc<Self>) {
        let (language, region, hl, gl, generation) = {
            let mut state = self.state.borrow_mut();
            state.page_cache.clear();
            state.page_generation += 1;
            let (hl, gl) = state.settings.effective_locale();
            (
                state.settings.content_language.clone(),
                state.settings.content_region.clone(),
                hl,
                gl,
                state.page_generation,
            )
        };
        self.invalidate_explore_artists();
        if let Some(ahead) = self.home_ahead.take() {
            ahead.abort();
        }
        self.api
            .set_content_locale(ContentLocale::new(language, region));
        self.ui().set_page_loading(true);
        let locale_ticket = settings::LOCALE_SAVES.ticket();
        let artists_ticket = settings::LIBRARY_ARTISTS_SAVES.ticket();
        let drop_caches = self.rt.spawn_blocking(move || {
            settings::drop_caches_for_locale(locale_ticket, artists_ticket, &hl, gl.as_deref())
        });
        self.spawn(drop_caches, move |app, _| {
            if app.state.borrow().page_generation == generation {
                app.reload();
            }
        });
    }

    pub(super) fn set_library_layout(self: &Rc<Self>, index: i32) {
        let layout = LibraryLayout::from_index(index);
        let changed = self.state.borrow().settings.library_layout != layout;
        self.update_settings(|s| s.library_layout = layout);
        if changed {
            self.refresh_library_view();
        }
    }

    pub(super) fn set_hides_podcasts(self: &Rc<Self>, on: bool) {
        let changed = self.state.borrow().settings.hides_podcasts != on;
        self.update_settings(|s| s.hides_podcasts = on);
        if !changed {
            return;
        }
        self.apply_hides_podcasts(on);
    }

    pub(super) fn set_shows_home_chips(self: &Rc<Self>, on: bool) {
        let changed = self.state.borrow().settings.shows_home_chips != on;
        self.update_settings(|s| s.shows_home_chips = on);
        if !changed {
            return;
        }
        self.apply_shows_home_chips(on);
    }

    // Back to full Home when turning mood pills off on a picked mood, else refresh the chip bar.
    fn apply_shows_home_chips(self: &Rc<Self>, on: bool) {
        let route = self.state.borrow().route.clone();
        if !on && matches!(route, Route::HomeMood(_)) {
            self.navigate(Route::Home, false);
        } else if route.is_home() {
            self.show_home_chips();
        }
    }

    /// Applies podcast visibility without clearing unrelated cached pages.
    fn apply_hides_podcasts(self: &Rc<Self>, on: bool) {
        if on {
            let route = self.state.borrow().route.clone();
            match route {
                Route::LibraryPodcasts => self.navigate(Route::Library, false),
                Route::Search(query, Some(SearchKind::Podcasts | SearchKind::Episodes)) => {
                    self.navigate(Route::Search(query, None), false);
                }
                Route::Search(_, kind) => {
                    let signed_in = self.state.borrow().signed_in;
                    let filters: Vec<SharedString> = SearchKind::filter_labels(true, signed_in)
                        .map(Into::into)
                        .collect();
                    let ui = self.ui();
                    let global = ui.global::<ApiGlobal>();
                    global.set_page_filters(ModelRc::new(VecModel::from(filters)));
                    // The account's own filters sit past the podcasts, so move up.
                    global.set_page_filter(SearchKind::filter(kind, true, signed_in));
                    self.reshow_page();
                }
                Route::Home | Route::HomeMood(_) | Route::Library => self.reshow_page(),
                _ => {}
            }
            return;
        }
        // Library skipped its Podcasts shelf while hidden, a fetch in flight too,
        // and Search needs podcast filters back.
        self.forget_page(&Route::Library);
        let route = {
            let mut state = self.state.borrow_mut();
            state
                .page_cache
                .retain(|route, _| !matches!(route, Route::Search(..)));
            state.route.clone()
        };
        match route {
            Route::Library | Route::Search(..) => self.reload(),
            Route::Home | Route::HomeMood(_) => self.reshow_page(),
            _ => {}
        }
    }

    /// Each opening of Settings starts on a settings-only backup.
    pub(super) fn reset_backup_ticks(&self) {
        self.bump_restore_generation();
        let ui = self.ui();
        let prefs = ui.global::<SettingsExtras>();
        prefs.set_backup_locals(false);
        prefs.set_backup_replay(false);
        prefs.set_backup_lyrics(false);
        prefs.set_backup_versions(false);
        prefs.set_backup_episodes(false);
    }

    /// So a backup read that lands after the user moved on is dropped.
    pub(super) fn bump_restore_generation(&self) -> u64 {
        let next = self.restore_generation.get().wrapping_add(1);
        self.restore_generation.set(next);
        next
    }

    /// The settings and any ticked stores, written off the UI thread; a store
    /// whose file didn't load fails the backup rather than going in empty.
    pub(super) fn back_up_settings(self: &Rc<Self>) {
        let (want_locals, want_replay, want_lyrics, want_versions, want_episodes) = {
            let ui = self.ui();
            let prefs = ui.global::<SettingsExtras>();
            (
                prefs.get_backup_locals(),
                prefs.get_backup_replay(),
                prefs.get_backup_lyrics(),
                prefs.get_backup_versions(),
                prefs.get_backup_episodes(),
            )
        };
        let unloaded = [
            (
                want_locals && settings::LocalLibrary::is_held(),
                BackupSection::Locals,
            ),
            (
                want_lyrics && settings::LyricsPicks::is_held(),
                BackupSection::Lyrics,
            ),
            (
                want_versions && settings::Versions::is_held(),
                BackupSection::Versions,
            ),
            (
                want_episodes && settings::Episodes::is_held(),
                BackupSection::Episodes,
            ),
        ]
        .into_iter()
        .find_map(|(held, section)| held.then_some(section));
        if let Some(section) = unloaded {
            self.toast(tr!("Couldn't back up the settings: {}", section.title()));
            return;
        }
        if want_episodes {
            self.keep_place();
        }
        if want_replay {
            self.flush_unsaved_replay();
        }
        let (snapshot, mut data) = {
            let state = self.state.borrow();
            let data = settings::BackupData {
                locals: want_locals.then(|| state.local_library.clone()),
                replay: None,
                lyrics: want_lyrics.then(|| state.lyrics.picks.clone()),
                versions: want_versions.then(|| state.versions.clone()),
                episodes: want_episodes.then(|| state.episodes.clone()),
            };
            (state.settings.clone(), data)
        };
        let file = format!(
            "{} {}.json",
            tr!("Lily settings"),
            super::local_now().date()
        );
        self.pick(
            Pick::Save(file),
            move |path| {
                if want_replay {
                    data.replay = Some(settings::Replay::load_strict()?);
                }
                snapshot.write_backup(&path, Some(&data))
            },
            |app, written| match written {
                Ok(()) => app.toast(tr!("Settings backed up")),
                Err(e) => app.toast(tr!("Couldn't back up the settings: {}", e)),
            },
        );
    }

    /// Reads and checks a backup whole off the UI thread, then asks first.
    pub(super) fn restore_settings(self: &Rc<Self>) {
        let expected = self.bump_restore_generation();
        self.pick(
            Pick::Open,
            |path| Settings::read_backup(&path),
            move |app, backup| {
                if app.restore_generation.get() != expected || !app.ui().get_settings_open() {
                    return;
                }
                match backup {
                    Ok(parsed) => {
                        let sections = parsed
                            .data
                            .as_ref()
                            .map(settings::BackupData::sections)
                            .unwrap_or_default();
                        let message = restore_confirm_message(&sections);
                        *app.pending_restore.borrow_mut() = Some(parsed);
                        let ui = app.ui();
                        let prefs = ui.global::<SettingsExtras>();
                        prefs.set_restore_backup_message(message.into());
                        prefs.set_restore_backup_open(true);
                    }
                    Err(e) => app.toast(e),
                }
            },
        );
    }

    /// Out of memory at once, as Replay alone can be many MB.
    fn take_pending_restore(&self) -> Option<settings::ParsedBackup> {
        self.bump_restore_generation();
        let parsed = self.pending_restore.borrow_mut().take();
        self.ui()
            .global::<SettingsExtras>()
            .set_restore_backup_open(false);
        parsed
    }

    pub(super) fn confirm_restore_backup(self: &Rc<Self>) {
        if let Some(parsed) = self.take_pending_restore() {
            self.apply_backup(parsed);
        }
    }

    pub(super) fn cancel_restore_backup(&self) {
        self.take_pending_restore();
    }

    /// Merged as it lands, so nothing changed meanwhile is lost; each change
    /// is followed as its control would, and the stores it carries replace ours.
    fn apply_backup(self: &Rc<Self>, parsed: settings::ParsedBackup) {
        let settings::ParsedBackup {
            settings: backup,
            data,
        } = parsed;
        let has_lyrics_backup = data.as_ref().is_some_and(|d| d.lyrics.is_some());
        let new = self.state.borrow().settings.with_backup(backup);
        let mut old = new.clone();
        self.restoring.set(true);
        self.update_settings(|s| std::mem::swap(s, &mut old));
        let ui = self.ui();
        // set once since the switches hold them while their confirm dialogs ask
        ui.set_block_ai(new.block_ai);
        ui.set_animated_art(new.animated_art);
        if new.look != old.look {
            self.apply_theme(&ui);
        } else if new.accent != old.accent {
            self.apply_accent(&ui);
        }
        if new.blocked_artists != old.blocked_artists {
            self.show_blocked();
            // only the newly blocked, as a menu's block does
            let added: Blocked = (new.blocked_artists.artists().iter())
                .filter(|a| !old.blocked_artists.matches(a))
                .cloned()
                .collect();
            self.leave_out_of_queue(&added);
        }
        if new.spared_artists != old.spared_artists {
            self.leave_out_unspared(&old.spared_artists);
        }
        if new.blocked_songs != old.blocked_songs {
            self.show_blocked();
            let added: settings::BlockedSongs = new
                .blocked_songs
                .songs()
                .iter()
                .filter(|song| !old.blocked_songs.contains(&song.id))
                .cloned()
                .collect();
            self.leave_out_blocked_songs(&added);
        }
        let hidden_changed = new.hidden_from_listen_again != old.hidden_from_listen_again;
        if hidden_changed {
            self.show_blocked();
        }
        let explicit_reload = new.explicit_filter != old.explicit_filter
            && self.follow_explicit_filter(old.explicit_filter, new.explicit_filter);
        if new.pinned != old.pinned {
            self.list_library();
            self.show_pins();
            self.mark_pins();
        }
        if new.equaliser_presets != old.equaliser_presets {
            self.show_eq_presets();
        }
        let player = &self.player;
        player.set_normalise(new.normalise);
        self.apply_equaliser();
        player.set_crossfeed(new.crossfeed);
        player.set_mono(new.mono);
        player.set_balance(new.balance);
        player.set_reverb(new.reverb);
        player.set_reverb_mix(new.reverb_mix);
        player.set_skip_silence(new.skip_silence);
        player.set_pause_on_unplug(new.pause_on_unplug);
        if new.sponsor_block != old.sponsor_block {
            // load or drop the segment cache off the UI thread when sponsorblock turns on or off
            if old.sponsor_block.is_empty() && !new.sponsor_block.is_empty() {
                let load = self
                    .rt
                    .spawn_blocking(crate::sponsorblock::SegmentMemory::load);
                self.spawn(load, |app, loaded| {
                    let Ok(loaded) = loaded else {
                        return;
                    };
                    let still_on = {
                        let mut state = app.state.borrow_mut();
                        if state.settings.sponsor_block.is_empty() {
                            false
                        } else {
                            if state.segments.entries.is_empty() {
                                state.segments = loaded;
                                state.sponsor.dirty = false;
                            } else {
                                for (id, entry) in loaded.entries {
                                    state.segments.entries.entry(id).or_insert(entry);
                                }
                            }
                            state.sponsor.reset(None);
                            true
                        }
                    };
                    if still_on {
                        app.refresh_sponsor_bands();
                        app.load_sponsorblock();
                    }
                });
            } else {
                if new.sponsor_block.is_empty() {
                    self.segments_timer.stop();
                    self.sponsor_timer.stop();
                    let mut state = self.state.borrow_mut();
                    state.segments = crate::sponsorblock::SegmentMemory::default();
                    state.sponsor.dirty = false;
                    state.sponsor.reset(None);
                }
                self.refresh_sponsor_bands();
                if !new.sponsor_block.is_empty() {
                    self.load_sponsorblock();
                }
            }
        }
        let locale_changed = (&new.content_language, &new.content_region)
            != (&old.content_language, &old.content_region);
        // one reload covers the explicit filter, the locale, podcasts, and Listen again
        if locale_changed || explicit_reload {
            if new.hides_podcasts || !new.shows_home_chips {
                let mut state = self.state.borrow_mut();
                if new.hides_podcasts {
                    match &state.route {
                        Route::LibraryPodcasts => state.route = Route::Library,
                        Route::Search(query, Some(SearchKind::Podcasts | SearchKind::Episodes)) => {
                            state.route = Route::Search(query.clone(), None);
                        }
                        _ => {}
                    }
                }
                if !new.shows_home_chips && matches!(state.route, Route::HomeMood(_)) {
                    state.route = Route::Home;
                }
            }
            if locale_changed {
                self.apply_content_locale();
            } else {
                self.reload();
            }
        } else {
            if new.shows_home_chips != old.shows_home_chips {
                self.apply_shows_home_chips(new.shows_home_chips);
            }
            if new.hides_podcasts != old.hides_podcasts {
                self.apply_hides_podcasts(new.hides_podcasts);
            } else if hidden_changed && self.state.borrow().route == Route::Home {
                self.reshow_page();
            }
        }
        if new.library_sorts != old.library_sorts {
            for route in [
                Route::Library,
                Route::LibraryPlaylists,
                Route::LibraryAlbums,
                Route::LibraryArtists,
                Route::LibrarySongs,
                Route::LibraryPodcasts,
            ] {
                self.forget_page(&route);
            }
        }
        let mut refresh_library = new.folders != old.folders
            || new.library_layout != old.library_layout
            || new.library_sorts != old.library_sorts
            || new.library_reversed != old.library_reversed;
        let metered = network::metered();
        if new.quality_now(|| metered) != old.quality_now(|| metered) {
            self.quality_changed();
        }
        if new.audio_cache_mb != old.audio_cache_mb {
            self.audio_cache_changed(new.audio_cache_mb);
        }
        if new.discord != old.discord
            || new.discord_display != old.discord_display
            || new.discord_show_paused != old.discord_show_paused
            || new.discord_show_button != old.discord_show_button
            || new.discord_hide_episodes != old.discord_hide_episodes
        {
            self.update_presence();
        }
        if new.animated_art != old.animated_art {
            self.refresh_motion();
        }
        if new.keep_screen_on != old.keep_screen_on {
            self.sync_keep_screen_on();
        }
        // Restored picks reload the lyrics below, which covers these.
        if !has_lyrics_backup {
            if new.fill_censored_lyrics != old.fill_censored_lyrics {
                self.refresh_censored_lyrics();
            }
            if (new.lyrics_translation, new.lyrics_romanisation)
                != (old.lyrics_translation, old.lyrics_romanisation)
            {
                self.make_lyrics_extras();
            }
            if new.lyrics_offset != old.lyrics_offset {
                self.show_lyric_line(f64::from(ui.get_np_position()));
            }
        }
        // these act beyond the setting itself, so only run on a change
        if new.check_updates != old.check_updates {
            self.set_check_updates(new.check_updates);
        }
        if new.auto_download_updates != old.auto_download_updates {
            self.set_auto_download_updates(new.auto_download_updates);
        }
        if new.close_to_tray != old.close_to_tray {
            self.set_close_to_tray(new.close_to_tray);
        }
        if new.hotkeys != old.hotkeys {
            self.apply_hotkeys();
        }
        if new.transition() != old.transition() {
            self.change_transition(|_| ());
        }
        if new.albums_by_artist != old.albums_by_artist {
            self.set_albums_by_artist(new.albums_by_artist);
        }
        if new.block_ai != old.block_ai {
            self.set_block_ai(new.block_ai);
        }
        if new.own_flacs != old.own_flacs {
            self.set_own_flacs(new.own_flacs);
        }
        let mut update_speed = new.speed != old.speed;
        // Each file is replaced atomically, but a restore isn't atomic across them.
        let mut writes: Vec<RestoreWrite> = Vec::new();
        let mut locals_write = None;
        let mut replay_write: Option<RestoreWrite> = None;
        if let Some(data) = data {
            if let Some(locals) = data.locals {
                let copy = locals.clone();
                let missing_playlist = {
                    let mut state = self.state.borrow_mut();
                    state.local_library = locals;
                    matches!(
                        &state.route,
                        Route::LocalPlaylist(id) if state.local_library.playlist(id).is_none()
                    )
                };
                locals_write = Some(restore_write(
                    &settings::LOCAL_LIBRARY_SAVES,
                    copy,
                    settings::LocalLibrary::save_restored,
                ));
                if missing_playlist {
                    self.list_library();
                    self.navigate(Route::Library, false);
                    refresh_library = false;
                } else {
                    refresh_library = true;
                }
            }
            if let Some(replay) = data.replay {
                self.forget_replay_state();
                replay_write = Some(Box::new(move || match settings::Replay::restore(&replay) {
                    Ok(()) => true,
                    Err(e) => {
                        log::warn!("could not restore Replay: {e}");
                        false
                    }
                }));
            }
            if let Some(picks) = data.lyrics {
                writes.push(restore_write(
                    &settings::LYRICS_PICKS_SAVES,
                    picks.clone(),
                    settings::LyricsPicks::save_restored,
                ));
                let visible = self.lyrics_visible(&ui);
                self.leave_lyrics();
                {
                    let mut state = self.state.borrow_mut();
                    state.lyrics.restore_picks(picks);
                    state.sung_spans.clear();
                }
                if visible {
                    self.load_lyrics();
                }
            }
            // Left unsaved so a write that fails or never runs before quitting is saved again.
            if let Some(versions) = data.versions {
                let copy = versions.clone();
                {
                    let mut state = self.state.borrow_mut();
                    state.versions = versions;
                    state.versions_dirty = true;
                }
                writes.push(restore_write(
                    &settings::VERSIONS_SAVES,
                    copy,
                    settings::Versions::save_restored,
                ));
            }
            if let Some(episodes) = data.episodes {
                let copy = episodes.clone();
                let on_podcast = {
                    let mut state = self.state.borrow_mut();
                    state.episodes.replace(episodes);
                    matches!(state.route, Route::Podcast(_))
                };
                writes.push(restore_write(
                    &settings::EPISODES_SAVES,
                    copy,
                    settings::Episodes::save_restored,
                ));
                update_speed = true;
                if on_podcast && !(locale_changed || explicit_reload) {
                    self.reshow_page();
                }
            }
        }
        if refresh_library {
            self.refresh_library_view();
        }
        if update_speed {
            self.speed_changed();
        }
        self.restoring.set(false);
        let snapshot = self.state.borrow().settings.clone();
        let ticket = settings::SETTINGS_SAVES.ticket();
        self.saved_volume.set((snapshot.volume, snapshot.muted));
        self.settings_pending_ticket.set(ticket);
        self.settings_dirty.set(false);
        let saved_ticket = Arc::clone(&self.settings_saved_ticket);
        writes.push(Box::new(move || {
            let saved = snapshot.save_restored(ticket);
            if saved {
                saved_ticket.fetch_max(ticket, Ordering::Release);
            }
            saved
        }));
        let locals_restored = locals_write.is_some();
        let replay_restored = replay_write.is_some();
        let write = self.rt.spawn_blocking(move || {
            // Replay first, so no play handed over meanwhile is saved into the old file.
            let replay_written = replay_write.is_none_or(|write| write());
            let locals_written = locals_write.is_none_or(|write| write());
            let all = writes
                .into_iter()
                .fold(replay_written && locals_written, |all, write| {
                    let written = write();
                    all && written
                });
            (locals_written, all)
        });
        self.spawn(write, move |app, written| {
            if replay_restored {
                let route = app.state.borrow().route.clone();
                if matches!(route, Route::Replay(_)) {
                    app.navigate(route, false);
                }
            }
            let (locals_written, all) = written.unwrap_or((false, false));
            // Locals have no unsaved mark for persist, so a failed write is tried once more.
            if locals_restored && !locals_written {
                let retry = restore_write(
                    &settings::LOCAL_LIBRARY_SAVES,
                    app.state.borrow().local_library.clone(),
                    settings::LocalLibrary::save_restored,
                );
                app.rt.spawn_blocking(retry);
            }
            if all {
                app.toast(tr!("Settings restored"));
            } else {
                log::warn!("a restored backup's files weren't all written");
                app.toast(tr!("Couldn't restore the backup"));
            }
        });
    }

    /// Saves `choice` as the proxy for the next start, returning why it
    /// won't do, or nothing.
    pub(super) fn set_proxy(&self, choice: ProxyChoice) -> SharedString {
        match crate::http::save_proxy(choice) {
            Ok((saved, pending)) => {
                let ui = self.ui();
                let prefs = ui.global::<SettingsExtras>();
                let off = choice == ProxyChoice::Direct;
                prefs.set_proxy_mode(proxy_mode(off, saved.is_some()));
                prefs.set_proxy_detail(proxy_detail(off, saved.is_some(), pending).into());
                prefs.set_proxy_address(saved.unwrap_or_default().into());
                SharedString::new()
            }
            Err(e) => crate::i18n::text(e).into(),
        }
    }

    /// Plays through the device Settings lists at `index`, 0 being the default.
    pub(super) fn choose_output_device(&self, index: usize) {
        let device = match index.checked_sub(1) {
            None => None,
            Some(i) => match self.output_devices.borrow().get(i) {
                Some((id, name)) => Some(settings::OutputDevice {
                    id: id.clone(),
                    name: name.clone(),
                }),
                None => return,
            },
        };
        if device == self.state.borrow().settings.output_device {
            return;
        }
        self.player
            .set_output_device(device.as_ref().map(|d| d.id.clone()));
        self.update_settings(|s| s.output_device = device);
        self.show_output_device();
        // Until the engine says where it opened, the chosen one is taken.
        self.playing_on.take();
        self.output_changed();
    }
}

fn restore_confirm_message(sections: &[settings::BackupSection]) -> String {
    restore_confirm_message_in(i18n::code(), sections)
}

/// Japanese and Chinese list with 、 rather than a comma.
fn restore_confirm_message_in(lang: &str, sections: &[settings::BackupSection]) -> String {
    if sections.is_empty() {
        return tr!(
            "Your settings will change to the backup's. Any it doesn't have stay as they are."
        )
        .to_owned();
    }
    let sep = match lang {
        "ja" | "zh-Hans" => "、",
        _ => ", ",
    };
    let list: Vec<&str> = sections.iter().map(|s| s.title()).collect();
    tr!(
        "Your settings will change to the backup's. Any it doesn't have stay as they are. Replaced with the backup's too: {}.",
        list.join(sep)
    )
}

type RestoreWrite = Box<dyn FnOnce() -> bool + Send>;

/// A restored store's write, ticketed now so no save asked for earlier lands over it.
fn restore_write<T: Send + 'static>(
    saves: &settings::Saves,
    value: T,
    save: fn(&T, u64) -> bool,
) -> RestoreWrite {
    let ticket = saves.ticket();
    Box::new(move || save(&value, ticket))
}

/// The user's own preset first, so one saved from a built-in one can be deleted.
fn matching_eq_preset(settings: &Settings) -> (Option<usize>, &str) {
    let preset = (settings.eq_presets().enumerate())
        .filter(|(_, (_, gains))| **gains == settings.equaliser_gains)
        .min_by_key(|(i, _)| *i < crate::audio::eq::PRESETS.len());
    match preset {
        Some((i, (name, _))) => (Some(i), crate::audio::eq::preset_label(i, name)),
        None => (None, tr!("Custom")),
    }
}

/// Off, the matching preset's name, or Custom.
pub(super) fn equaliser_summary(settings: &Settings) -> String {
    if !settings.equaliser {
        return tr!("Off").to_owned();
    }
    matching_eq_preset(settings).1.to_owned()
}

/// Localised equaliser band label (`31 Hz`, `1 kHz`, etc.).
pub(super) fn eq_band_label(hz: f64) -> String {
    if hz >= 1_000.0 {
        tr!("{} kHz", i18n::decimal((hz / 1_000.0).to_string()))
    } else {
        tr!("{} Hz", hz)
    }
}

struct CachedLocaleEntry {
    code: &'static str,
    code_lower: String,
    name: SharedString,
    name_lower: String,
}

struct CachedLocales {
    ui_locale: &'static str,
    default_name: &'static str,
    default_lower: String,
    entries: Vec<CachedLocaleEntry>,
}

impl CachedLocales {
    fn build(region: bool) -> Self {
        let ui_locale = i18n::code();
        let default_name = if region {
            tr!("Follow Windows")
        } else {
            tr!("Follow app language")
        };
        let codes: &[&'static str] = if region {
            &i18n::CONTENT_REGIONS
        } else {
            &i18n::CONTENT_LANGUAGES
        };
        let mut entries: Vec<CachedLocaleEntry> = codes
            .iter()
            .map(|&code| {
                let name = if region {
                    i18n::content_region_name(code)
                } else {
                    i18n::content_language_name(code)
                };
                let name_lower = name.to_lowercase();
                CachedLocaleEntry {
                    code,
                    code_lower: code.to_lowercase(),
                    name: name.into(),
                    name_lower,
                }
            })
            .collect();
        entries.sort_unstable_by(|a, b| {
            a.name_lower
                .cmp(&b.name_lower)
                .then_with(|| a.code.cmp(b.code))
        });
        Self {
            ui_locale,
            default_name,
            default_lower: default_name.to_lowercase(),
            entries,
        }
    }
}

thread_local! {
    /// Pre-sorted Music language (`.0`) and region (`.1`) lists cached per UI locale.
    static LOCALE_CACHE: RefCell<(Option<CachedLocales>, Option<CachedLocales>)> =
        const { RefCell::new((None, None)) };
}

/// Filtered, alphabetically sorted options for the Music language or region picker.
fn locale_options(region: bool, current: Option<&str>, query: &str) -> Vec<LocaleOption> {
    let needle = query.trim().to_lowercase();
    let ui_locale = i18n::code();
    LOCALE_CACHE.with_borrow_mut(|cache| {
        let slot = if region { &mut cache.1 } else { &mut cache.0 };
        if slot.as_ref().is_none_or(|c| c.ui_locale != ui_locale) {
            *slot = Some(CachedLocales::build(region));
        }
        let cached = slot.as_ref().expect("locale cache populated above");
        let mut out = Vec::with_capacity(cached.entries.len() + 1);
        if needle.is_empty() || cached.default_lower.contains(&needle) {
            out.push(LocaleOption {
                code: SharedString::new(),
                name: cached.default_name.into(),
                selected: current.is_none(),
            });
        }
        for entry in &cached.entries {
            if needle.is_empty()
                || entry.name_lower.contains(&needle)
                || entry.code_lower.contains(&needle)
            {
                out.push(LocaleOption {
                    code: entry.code.into(),
                    name: entry.name.clone(),
                    selected: current == Some(entry.code),
                });
            }
        }
        out
    })
}

/// A size in decimal units, as the audio cache's are offered.
pub(super) fn size_text(bytes: u64) -> String {
    // From where MB would round to 1000.
    if bytes >= 999_500_000 {
        let gb = (bytes as f64 / 1e8).round() / 10.0;
        tr!("{} GB", i18n::decimal(gb.to_string()))
    } else {
        tr!("{} MB", (bytes as f64 / 1e6).round())
    }
}

/// A track's file size: KB under 1 MB, then one decimal place.
pub(super) fn file_size_text(bytes: u64) -> String {
    if bytes >= 999_500_000 {
        size_text(bytes)
    } else if bytes >= 1_000_000 {
        let mb = (bytes as f64 / 1e5).round() / 10.0;
        tr!("{} MB", i18n::decimal(mb.to_string()))
    } else {
        tr!("{} KB", (bytes as f64 / 1e3).round())
    }
}

/// The proxy row's pill: Windows', off, or the user's own.
pub(super) fn proxy_mode(off: bool, saved: bool) -> i32 {
    if off { 1 } else { 2 * i32::from(saved) }
}

/// The caches Storage lists under the audio one, each in a folder of its own.
#[derive(Clone, Copy)]
enum Cache {
    Artwork,
    Lyrics,
    Translations,
    Motion,
    Pages,
}

impl Cache {
    const ALL: [Self; 5] = [
        Cache::Artwork,
        Cache::Lyrics,
        Cache::Translations,
        Cache::Motion,
        Cache::Pages,
    ];

    fn name(self) -> &'static str {
        match self {
            Cache::Artwork => tr!("Artwork"),
            Cache::Lyrics => tr!("Lyrics"),
            Cache::Translations => tr!("Lyrics translations"),
            Cache::Motion => tr!("Animated artwork"),
            Cache::Pages => tr!("Saved pages"),
        }
    }

    fn dir(self) -> PathBuf {
        match self {
            Cache::Artwork => images::disk_dir().to_owned(),
            Cache::Lyrics => crate::lyrics_cache::dir(),
            Cache::Translations => crate::api::lyrics::translate::data_dir(),
            Cache::Motion => crate::motion::dir(),
            Cache::Pages => settings::pages_dir(),
        }
    }

    /// Every file in the others is cache; motion keeps its sign-in tokens beside the clips.
    fn counts(self, path: &Path) -> bool {
        !matches!(self, Cache::Motion) || crate::motion::is_clip(path)
    }

    /// Blocking.
    fn size(self) -> u64 {
        settings::size(&self.dir(), |path| self.counts(path))
    }

    /// Blocking; files in use stay, as Windows won't delete them.
    fn clear(self) {
        let remove = |path: &Path| std::fs::remove_file(path).is_ok();
        match self {
            // Its own way, so a save in flight can't bring a page back.
            Cache::Pages => settings::remove_pages(),
            _ => {
                // Likewise a lyrics save in flight can't bring a song back.
                if matches!(self, Cache::Lyrics) {
                    crate::lyrics_cache::refuse_older_writes();
                }
                settings::prune(&self.dir(), 0, None, remove, |path| self.counts(path));
                // The index would otherwise keep answering for the deleted files.
                if matches!(self, Cache::Artwork) {
                    images::forget_disk_index();
                }
            }
        }
    }
}

/// Each cache row's name, shown and in English, so Settings search finds either.
pub(super) fn cache_entries() -> [(&'static str, &'static str); 5] {
    [
        (Cache::Artwork.name(), "Artwork"),
        (Cache::Lyrics.name(), "Lyrics"),
        (Cache::Translations.name(), "Lyrics translations"),
        (Cache::Motion.name(), "Animated artwork"),
        (Cache::Pages.name(), "Saved pages"),
    ]
}

/// What the proxy row says of the choice saved, which is `pending` until the
/// next start, as the clients took theirs at startup.
pub(super) fn proxy_detail(off: bool, saved: bool, pending: bool) -> &'static str {
    match (off, saved, pending) {
        (true, _, false) => tr!("Connects directly, without any proxy."),
        (true, _, true) => tr!("Connects directly from Lily's next start."),
        (_, true, false) => tr!("Connects through this proxy."),
        (_, true, true) => tr!("Connects through this proxy from Lily's next start."),
        (_, false, false) => tr!("Follows the proxy set in Windows."),
        (_, false, true) => tr!("Follows the proxy set in Windows from Lily's next start."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_sizes_as_offered() {
        assert_eq!(size_text(0), "0 MB");
        assert_eq!(size_text(12_400_000), "12 MB");
        assert_eq!(size_text(999_499_999), "999 MB");
        assert_eq!(size_text(999_500_000), "1 GB", "never 1000 MB");
        assert_eq!(size_text(1_000_000_000), "1 GB");
        assert_eq!(size_text(1_460_000_000), "1.5 GB");
    }

    #[test]
    fn formats_track_file_sizes() {
        assert_eq!(file_size_text(0), "0 KB");
        assert_eq!(file_size_text(842_000), "842 KB");
        assert_eq!(file_size_text(999_499), "999 KB");
        assert_eq!(file_size_text(1_000_000), "1 MB");
        assert_eq!(file_size_text(3_400_000), "3.4 MB");
        assert_eq!(file_size_text(999_499_999), "999.5 MB");
        assert_eq!(file_size_text(999_500_000), "1 GB");
        assert_eq!(file_size_text(1_200_000_000), "1.2 GB");
    }

    #[test]
    fn summarises_equaliser_state() {
        let mut settings = Settings::default();
        assert_eq!(equaliser_summary(&settings), "Off");

        settings.equaliser_gains = crate::audio::eq::PRESETS[1].1;
        assert_eq!(equaliser_summary(&settings), "Off");
        assert_eq!(matching_eq_preset(&settings), (Some(1), "Bass boost"));

        settings.equaliser = true;
        assert_eq!(equaliser_summary(&settings), "Bass boost");

        let custom_gains = [1.0, 2.0, -1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 3.0];
        settings.equaliser_gains = custom_gains;
        assert_eq!(equaliser_summary(&settings), "Custom");
        assert_eq!(matching_eq_preset(&settings), (None, "Custom"));

        assert!(settings.save_eq_preset("Late night"));
        assert_eq!(equaliser_summary(&settings), "Late night");

        // user presets matching a built-in curve still win over the built-in label
        settings.equaliser_gains = crate::audio::eq::PRESETS[0].1;
        assert!(settings.save_eq_preset("My flat"));
        assert_eq!(equaliser_summary(&settings), "My flat");
    }

    #[test]
    fn counts_only_motion_clips_never_its_tokens() {
        for kept in ["apple-token.txt", "spotify.json", "misses.json"] {
            assert!(!Cache::Motion.counts(Path::new(kept)), "{kept}");
        }
        assert!(Cache::Motion.counts(Path::new("x-canvas.mp4")));
        assert!(Cache::Motion.counts(Path::new("x-canvas.0.part")));
        assert!(Cache::Lyrics.counts(Path::new("dQw4w9WgXcQ.json")));
    }

    #[test]
    fn formats_eq_band_labels_and_filters_locales() {
        assert_eq!(eq_band_label(31.0), "31 Hz");
        assert_eq!(eq_band_label(1_000.0), "1 kHz");
        assert_eq!(eq_band_label(16_000.0), "16 kHz");

        let all_langs = locale_options(false, None, "");
        assert_eq!(all_langs.len(), i18n::CONTENT_LANGUAGES.len() + 1);
        assert!(all_langs[0].code.is_empty() && all_langs[0].selected);

        let by_code = locale_options(true, Some("JP"), "jp");
        assert!(by_code.iter().any(|o| o.code == "JP" && o.selected));

        let missing = locale_options(true, None, "zzzz-no-such-region");
        assert!(missing.is_empty());
    }

    #[test]
    fn formats_restore_confirmation_message_for_extra_sections() {
        use settings::BackupSection;

        assert_eq!(
            restore_confirm_message(&[]),
            "Your settings will change to the backup's. Any it doesn't have stay as they are."
        );
        assert_eq!(
            restore_confirm_message(&[BackupSection::Replay]),
            "Your settings will change to the backup's. Any it doesn't have stay as they are. Replaced with the backup's too: Replay stats."
        );
        assert_eq!(
            restore_confirm_message(&[
                BackupSection::Locals,
                BackupSection::Replay,
                BackupSection::Episodes,
            ]),
            "Your settings will change to the backup's. Any it doesn't have stay as they are. Replaced with the backup's too: Playlists on this PC, Replay stats, Where episodes were left."
        );
        assert!(
            restore_confirm_message_in("ja", &[BackupSection::Locals, BackupSection::Replay])
                .contains("Playlists on this PC、Replay stats")
        );
        assert_eq!(cache_entries().len(), Cache::ALL.len());
    }
}
