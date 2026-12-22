use std::rc::Rc;

use slint::ComponentHandle;

use super::{App, library::replay::this_month};
use crate::{
    AboutTextState, Api as ApiGlobal, AppWindow, CastState, CommandPalette, ConfirmDedupState,
    CreditsDialogState, FolderDialogState, HistoryImport, LocalMatchState, LocalePicker,
    LyricShare, LyricsExtras, LyricsSearchState, PageFind, PageSelection, PlaylistImport,
    PlaylistPickerExtras, ReplayExtras, ReplayRange, ReplayStory, SelfTest, SettingsExtras,
    StatsDialogState, UploadBanner, VersionsDialogState, WhatsNew,
    api::{Rating, ReplayPeriod, Route, Track, UploadList},
    audio::eq,
    audio_cache::AudioCache,
    http::ProxyChoice,
    platform::network,
    scrobbling::Service,
    settings::{
        Accent, KeepScreenOn, Look, MAX_LYRICS_OFFSET, Quality, SCROBBLE_PERCENTS, StartPage,
    },
    sponsorblock::SegmentCategory,
};

impl App {
    pub(super) fn bind(self: &Rc<Self>, ui: &AppWindow) {
        // `on!(on_x, ...)` binds a window callback, `on!(api.on_x, ...)` one
        // of the `Api` global's.
        macro_rules! on {
            ($target:ident . $setter:ident, |$app:ident $(, $arg:ident)*| $body:expr) => {{
                let weak = Rc::downgrade(self);
                $target.$setter(move |$($arg),*| {
                    weak.upgrade().map(|$app| $body).unwrap_or_default()
                });
            }};
            ($setter:ident, $($rest:tt)*) => {
                on!(ui.$setter, $($rest)*)
            };
        }

        on!(on_go, |app, nav| app.go(&nav));
        on!(on_back, |app| app.go_back());
        on!(on_forward, |app| app.go_forward());
        on!(on_search, |app, query| app.search(&query));
        on!(on_search_edited, |app, query| app
            .suggest(query.to_string()));
        on!(on_forget_search, |app, query| app.forget_search(&query));
        on!(on_toggle_play, |app| app.toggle_play());
        on!(on_next, |app| app.skip());
        on!(on_previous, |app| app.previous());
        on!(on_skip_by, |app, secs| app.skip_by(f64::from(secs)));
        on!(on_chapter_clicked, |app, index| app
            .seek_to_chapter(index as usize));
        on!(on_seek, |app, fraction| app.seek_fraction(fraction));
        on!(on_set_loop, |app, start, end| app.set_loop(start, end));
        on!(on_set_volume, |app, volume, committed| app
            .set_volume(volume, committed));
        on!(on_toggle_mute, |app| app.toggle_mute());
        on!(on_toggle_shuffle, |app| app.toggle_shuffle());
        on!(on_cycle_repeat, |app| app.cycle_repeat());
        on!(on_set_sleep, |app, minutes| app.set_sleep(minutes));
        on!(on_extend_sleep, |app| app.extend_sleep());
        on!(on_queue_clicked, |app, index, control, shift| app
            .queue_clicked(index as usize, control, shift));
        on!(on_queue_move, |app, from, to| app
            .queue_move(from as usize, to as usize));
        on!(on_queue_remove, |app, index| app
            .queue_remove(vec![index as usize]));
        on!(on_queue_remove_selected, |app| app
            .queue_remove(app.selected_rows()));
        on!(on_queue_play_next, |app, index| app
            .queue_play_next(vec![index as usize]));
        on!(on_queue_play_next_selected, |app| app
            .queue_play_next(app.selected_rows()));
        on!(on_queue_clear_selection, |app| app.clear_selection());
        on!(on_queue_clear, |app| app.queue_clear());
        on!(on_queue_save, |app| app.save_queue_as_playlist());
        on!(on_panel_tab_changed, |app, tab| match tab {
            1 => app.load_lyrics(),
            2 => app.load_related(),
            _ => {}
        });
        on!(on_toggle_mini_player, |app| app.toggle_mini_player());
        on!(on_quit, |app| app.quit());
        on!(on_full_player_changed, |app| {
            app.load_cover();
            app.refresh_motion();
            app.sync_eq();
            app.sync_keep_screen_on();
            let ui = app.ui();
            if ui.get_full_player() {
                app.load_lyrics();
                // The lit line stood still while the lyrics were hidden.
                app.show_lyric_line(f64::from(ui.get_np_position()));
            } else {
                app.load_related();
                app.show_cursor();
            }
        });
        on!(on_lyrics_shown_changed, |app| app.sync_keep_screen_on());
        on!(on_queue_drawer_changed, |app| app.sync_eq());
        on!(on_lyric_clicked, |app, index| {
            let start = {
                let state = app.state.borrow();
                let shift = state.lyrics.shift(state.settings.lyrics_offset);
                (state.lyrics.shown.starts.get(index as usize)).map(|start| start + shift)
            };
            if let Some(start) = start {
                app.seek_to(start);
            }
        });
        on!(on_np_go_artist, |app| {
            let route = app
                .state
                .borrow()
                .queue
                .current()
                .and_then(Track::artist_route);
            if let Some(route) = route {
                app.ui().set_full_player(false);
                app.navigate(route, true);
            }
        });
        on!(on_np_go_album, |app| {
            let id = app
                .state
                .borrow()
                .queue
                .current()
                .and_then(|t| t.album_id().map(str::to_owned));
            if let Some(id) = id {
                app.ui().set_full_player(false);
                app.navigate(Route::Album(id), true);
            }
        });
        on!(on_open_stats, |app| app.open_stats());
        on!(on_sign_in, |app, cookie| app.sign_in(cookie.to_string()));
        on!(on_sign_in_browser, |app| app.sign_in_with_google());
        on!(on_sign_out, |app| app.sign_out());
        on!(on_set_normalise, |app, index| {
            let level = crate::audio::Normalise::from_index(index);
            app.update_settings(|s| s.normalise = level);
            app.player.set_normalise(level);
        });
        on!(on_set_animated_art, |app, value| {
            app.update_settings(|s| s.animated_art = value);
            app.refresh_motion();
        });
        on!(on_set_block_ai, |app, value| app.set_block_ai(value));
        on!(on_set_lossless, |app, value| app.set_lossless(value));
        on!(on_spotify_sign_in, |app| app.sign_in_to_spotify());
        on!(on_spotify_sign_out, |app| app.sign_out_of_spotify());
        on!(on_set_discord, |app, value| {
            app.update_settings(|s| s.discord = value);
            app.update_presence();
        });
        on!(on_set_discord_display, |app, index| app
            .set_discord_display(index));
        on!(on_toggle_discord_show_paused, |app, value| app
            .set_discord_show_paused(value));
        on!(on_toggle_discord_show_button, |app, value| app
            .set_discord_show_button(value));
        on!(on_toggle_discord_hide_episodes, |app, value| app
            .set_discord_hide_episodes(value));
        on!(on_sidebar_changed, |app, collapsed| app
            .update_settings(|s| s.sidebar_collapsed = collapsed));
        on!(on_set_quality, |app, index| {
            let quality = Quality::from_index(index);
            app.update_settings(|s| s.set_quality(quality));
            app.quality_changed();
        });
        on!(on_set_metered_quality, |app, index| {
            let quality = (index > 0).then(|| Quality::from_index(index - 1));
            let metered = network::metered();
            let before = app.state.borrow().settings.quality_now(|| metered);
            app.update_settings(|s| s.metered_quality = quality);
            // Streams resolved ahead stay while the quality in force does.
            if app.state.borrow().settings.quality_now(|| metered) != before {
                app.quality_changed();
            }
        });
        on!(on_set_crossfade, |app, value| app
            .change_transition(|s| s.crossfade = value));
        on!(on_set_crossfade_secs, |app, index| {
            if let Some(&secs) = crate::settings::CROSSFADE_SECS.get(index as usize) {
                app.change_transition(|s| s.crossfade_secs = secs);
            }
        });
        on!(on_set_automix, |app, value| app
            .change_transition(|s| s.automix = value));
        on!(on_set_fade_on_skip, |app, value| app
            .update_settings(|s| s.fade_on_skip = value));
        on!(on_set_own_flacs, |app, value| app.set_own_flacs(value));
        on!(on_set_pause_on_unplug, |app, value| {
            app.update_settings(|s| s.pause_on_unplug = value);
            app.player.set_pause_on_unplug(value);
        });
        on!(on_set_equaliser, |app, on| app
            .change_equaliser(|s| s.equaliser = on));
        on!(on_set_eq_preset, |app, index| {
            let gains = (app.state.borrow().settings.eq_presets())
                .nth(index as usize)
                .map(|(_, gains)| *gains);
            if let Some(gains) = gains {
                app.change_equaliser(|s| {
                    s.equaliser = true;
                    s.equaliser_gains = gains;
                });
            }
        });
        on!(on_save_eq_preset, |app, name| app.save_eq_preset(&name));
        // Listed for the device's name, as it may be one Settings hasn't listed.
        on!(on_hp_shown, |app| {
            app.show_headphones();
            app.list_output_devices();
        });
        on!(on_hp_search, |app, query| app.search_headphones(query));
        on!(on_hp_pick, |app, index| app.pick_headphones(index as usize));
        on!(on_hp_remove, |app| app.remove_headphones());
        on!(on_hp_set_on, |app, on| app.set_headphones_on(on));
        on!(on_delete_eq_preset, |app, index| app
            .delete_eq_preset(index as usize));
        on!(on_set_eq_band, |app, band, value, done| {
            // Whole dB steps; saved once the slider is let go.
            // Adding 0 turns the -0 just left of centre into 0.
            let db = ((value * 2.0 - 1.0) * eq::MAX_DB).round() + 0.0;
            app.set_eq_band(band as usize, db, done);
        });
        let prefs = ui.global::<SettingsExtras>();
        on!(prefs.on_set_widen, |app, on| {
            app.update_settings(|s| s.widen = on);
            app.player.set_widen(on);
        });
        on!(prefs.on_set_crossfeed, |app, index| {
            let crossfeed = crate::audio::Crossfeed::from_index(index);
            app.update_settings(|s| s.crossfeed = crossfeed);
            app.player.set_crossfeed(crossfeed);
        });
        on!(on_set_mono, |app, on| {
            app.update_settings(|s| s.mono = on);
            app.player.set_mono(on);
        });
        on!(on_set_reverb, |app, index| {
            let reverb = crate::audio::Reverb::from_index(index);
            app.update_settings(|s| s.reverb = reverb);
            app.player.set_reverb(reverb);
        });
        on!(on_set_balance, |app, value, done| {
            // Whole percents, snapping to centre near the middle.
            let balance = ((value * 2.0 - 1.0) * 100.0).round() / 100.0;
            let balance = if balance.abs() < 0.05 { 0.0 } else { balance };
            app.slide(
                balance,
                done,
                |s| &mut s.balance,
                |ui, b| ui.set_balance(b),
                |app, b| app.player.set_balance(b),
            );
        });
        on!(prefs.on_set_reverb_mix, |app, value, done| {
            let mix = (value * 100.0).round() / 100.0;
            app.slide(
                mix,
                done,
                |s| &mut s.reverb_mix,
                |ui, mix| ui.global::<SettingsExtras>().set_reverb_mix(mix),
                |app, mix| app.player.set_reverb_mix(mix),
            );
        });
        on!(on_set_look, |app, index| {
            app.update_settings(|s| s.look = Look::from_index(index));
            app.apply_theme(&app.ui());
        });
        on!(on_set_accent, |app, index| {
            app.update_settings(|s| s.accent = Accent::from_index(index));
            app.apply_accent(&app.ui());
        });
        // Applies from the next start, as Rust's strings are already shown.
        on!(on_set_language, |app, index| {
            let language = crate::i18n::setting(usize::try_from(index).unwrap_or_default());
            app.update_settings(|s| s.language = language.to_owned());
        });
        on!(on_lastfm_connect, |app| app.connect_lastfm());
        on!(on_lastfm_disconnect, |app| app
            .disconnect_scrobbling(Service::LastFm));
        on!(on_listenbrainz_connect, |app, token| app
            .connect_listenbrainz(&token));
        on!(on_listenbrainz_disconnect, |app| app
            .disconnect_scrobbling(Service::ListenBrainz));
        on!(on_set_youtube_history, |app, value| app
            .update_settings(|s| s.youtube_history = value));
        on!(on_set_history_paused, |app, value| app
            .update_settings(|s| s.history_paused = value));
        on!(on_set_play_counts_after, |app, index| {
            if let Some(&secs) = crate::settings::PLAY_COUNT_SECS.get(index as usize) {
                app.update_settings(|s| s.play_counts_after = secs);
            }
        });
        on!(on_toast_acted, |app| app.toast_acted());
        on!(on_toast_hovered, |app, on| app.toast_hovered(on));
        on!(on_set_rating_buttons, |app, value| app
            .update_settings(|s| s.rating_buttons = value));
        on!(on_set_show_time_left, |app, on| app
            .update_settings(|s| s.show_time_left = on));
        on!(prefs.on_set_skip_disliked, |app, value| app
            .set_skip_disliked(value));
        on!(on_retry_library, |app| app.load_library());
        let extras = ui.global::<LyricsExtras>();
        on!(extras.on_cycle_translate, |app| app
            .cycle_lyrics_translation());
        on!(extras.on_report_wrong, |app| app.report_wrong_lyrics());
        on!(extras.on_set_romanise, |app, on| {
            app.update_settings(|s| s.lyrics_romanisation = on);
            app.make_lyrics_extras();
        });
        on!(extras.on_pick_source, |app, index| app
            .pick_lyrics_source(index));
        on!(extras.on_open_search, |app| app.open_lyrics_search());
        on!(extras.on_set_offset, |app, tenths| app
            .set_lyrics_offset(tenths));
        let share = ui.global::<LyricShare>();
        on!(share.on_toggle_picking, |app| app.toggle_lyric_picking());
        on!(share.on_cancel_picking, |app| app.cancel_lyric_picking());
        on!(share.on_pick, |app, index| app.pick_lyric_line(index));
        on!(share.on_share, |app| app.share_lyrics());
        on!(share.on_set_format, |app, format| app
            .set_lyric_share_format(format));
        on!(share.on_save, |app| app.save_lyric_card());
        on!(share.on_copy, |app| app.copy_lyric_card());
        on!(share.on_closing, |app| app.lyric_share_closing());
        on!(share.on_closed, |app| app.lyric_share_closed());
        let import = ui.global::<PlaylistImport>();
        on!(import.on_pick, |app, index| app
            .pick_import_row(index as usize));
        on!(import.on_open_link, |app, link| app
            .import_spotify_link(&link));
        on!(import.on_retry, |app| app.retry_import());
        on!(import.on_create, |app, name| app.create_import(&name));
        on!(import.on_close, |app| app.close_import());
        on!(import.on_closed, |app| app.import_closed());
        let story = ui.global::<ReplayStory>();
        on!(story.on_step, |app, delta| app.step_replay_story(delta));
        on!(story.on_jump, |app, index| app.jump_replay_story(index));
        on!(story.on_start, |app| app.start_replay_story());
        on!(story.on_toggle_pause, |app| app.toggle_replay_story_pause());
        on!(story.on_toggle_mute, |app| app.toggle_replay_story_mute());
        on!(story.on_set_held, |app, held| app
            .set_replay_story_held(held));
        on!(story.on_close, |app| app.close_replay_story());
        on!(story.on_save, |app| app.save_replay_card());
        on!(story.on_copy, |app| app.copy_replay_card());
        on!(story.on_closed, |app| app.replay_story_closed());
        let replay_extras = ui.global::<ReplayExtras>();
        on!(replay_extras.on_open_story, |app| app.open_replay_story());
        on!(replay_extras.on_open_import, |app| app
            .open_history_import());
        let replay_range = ui.global::<ReplayRange>();
        on!(replay_range.on_set_picking, |app, which| app
            .set_replay_range_picking(which));
        on!(replay_range.on_step_month, |app, delta| app
            .step_replay_range_month(delta));
        on!(replay_range.on_pick_day, |app, day| app
            .pick_replay_range_day(day));
        on!(replay_range.on_confirm, |app| app.confirm_replay_range());
        on!(replay_range.on_close, |app| app.close_replay_range());
        on!(replay_range.on_closed, |app| app.replay_range_closed());
        let history_import = ui.global::<HistoryImport>();
        on!(history_import.on_pick_files, |app| app.pick_history_files());
        on!(history_import.on_fetch_lastfm, |app, user| app
            .fetch_lastfm_history(&user));
        on!(history_import.on_retry, |app| app.retry_history_import());
        on!(history_import.on_choose_match, |app, index| app
            .open_import_match(true, index as usize));
        on!(history_import.on_add, |app| app.confirm_history_import());
        on!(history_import.on_back, |app| app.reset_history_import());
        on!(history_import.on_close, |app| app.close_history_import());
        on!(history_import.on_closed, |app| app.history_import_closed());
        on!(prefs.on_install_automix_models, |app| app
            .install_automix_models());
        on!(prefs.on_cancel_automix_models_install, |app| app
            .cancel_automix_models_install());
        on!(prefs.on_remove_automix_models, |app| app
            .remove_automix_models());
        on!(prefs.on_set_skip_silence, |app, on| app
            .set_skip_silence(on));
        on!(prefs.on_set_auto_download_updates, |app, on| app
            .set_auto_download_updates(on));
        on!(prefs.on_show_update_notes, |app| app.show_update_notes());
        on!(prefs.on_set_sponsor_block, |app, index, on| {
            if let Some(&category) = SegmentCategory::ALL.get(index as usize) {
                app.set_sponsor_block(category, on);
            }
        });
        prefs.on_open_sponsorblock(App::open_sponsorblock);
        on!(prefs.on_open_locale_picker, |app, region| app
            .open_locale_picker(region));
        on!(prefs.on_set_library_layout, |app, index| app
            .set_library_layout(index));
        on!(prefs.on_set_hides_podcasts, |app, on| app
            .set_hides_podcasts(on));
        on!(prefs.on_set_shows_home_chips, |app, on| app
            .set_shows_home_chips(on));
        on!(prefs.on_set_lyrics_offset, |app, value, done| {
            let max = f32::from(MAX_LYRICS_OFFSET);
            let tenths = ((value * 2.0 - 1.0) * max).round() as i8;
            app.slide(
                tenths,
                done,
                |s| &mut s.lyrics_offset,
                |ui, tenths| {
                    ui.global::<SettingsExtras>()
                        .set_lyrics_offset(tenths.into());
                },
                |app, _| {
                    app.show_lyric_line(f64::from(app.ui().get_np_position()));
                },
            );
        });
        on!(prefs.on_set_fill_censored_lyrics, |app, value| app
            .set_fill_censored_lyrics(value));
        on!(prefs.on_set_explicit_filter, |app, index| app
            .set_explicit_filter(index));
        on!(prefs.on_set_crossfade_curve, |app, index| app
            .change_transition(
                |s| s.crossfade_curve = crate::audio::FadeCurve::from_index(index)
            ));
        on!(prefs.on_unblock_song, |app, index| app
            .unblock_song_at(index as usize));
        on!(prefs.on_open_self_test, |app| app.open_self_test());
        on!(prefs.on_capture_hotkey, |app, index| app
            .capture_hotkey(index));
        // Windows reads capture from the tray window's own key messages; other
        // desktops have no such window, and the UI feeds the keys instead.
        #[cfg(not(windows))]
        on!(prefs.on_feed_hotkey, |_app, text, control, alt, shift, meta| {
            use crate::platform::hotkeys;
            if let Some(key) = hotkeys::keysym(&text) {
                hotkeys::feed_key(key, hotkeys::modifiers_from(control, alt, shift, meta));
            }
        });
        on!(prefs.on_set_hotkey, |app, index, on| app
            .set_hotkey_on(index, on));
        on!(prefs.on_set_resume_on_open, |app, on| app
            .update_settings(|s| s.resume_on_open = on));
        on!(prefs.on_show_storage, |app| app.show_storage(|| ()));
        on!(prefs.on_clear_cache, |app, index| app.clear_cache(index));
        on!(prefs.on_set_song_notifications, |app, on| app
            .update_settings(|s| s.song_notifications = on));
        on!(prefs.on_show_launch_at_sign_in, |app| app.show_autostart());
        on!(prefs.on_set_launch_at_sign_in, |app, index| app
            .set_autostart(index));
        on!(prefs.on_show_accounts, |app| app.show_accounts());
        on!(prefs.on_hide_accounts, |app| app.hide_accounts());
        on!(prefs.on_choose_channel, |app, index| app
            .choose_channel(index as usize));
        on!(prefs.on_switch_account, |app, index| app
            .switch_account_at(index as usize));
        on!(prefs.on_remove_account, |app, index| app
            .remove_account_at(index as usize));
        on!(prefs.on_set_avoid_queue_duplicates, |app, value| app
            .update_settings(|s| s.avoid_queue_duplicates = value));
        on!(prefs.on_set_tap_keeps_queue, |app, value| app
            .update_settings(|s| s.tap_keeps_queue = value));
        on!(prefs.on_set_start_page, |app, index| app.update_settings(
            |s| s.start_page = StartPage::from_index(index)
        ));
        on!(prefs.on_set_keep_screen_on, |app, index| app
            .update_settings(
                |s| s.keep_screen_on = KeepScreenOn::from_index(index)
            ));
        on!(prefs.on_set_lastfm_love, |app, value| app
            .update_settings(|s| s.lastfm_love = value));
        on!(prefs.on_set_scrobble_percent, |app, index| {
            if let Some(&percent) = SCROBBLE_PERCENTS.get(index as usize) {
                app.update_settings(|s| s.scrobble_percent = percent);
            }
        });
        on!(prefs.on_restore_listen_again, |app, index| app
            .restore_listen_again_at(index as usize));
        on!(prefs.on_confirm_restore_backup, |app| app
            .confirm_restore_backup());
        on!(prefs.on_cancel_restore_backup, |app| app
            .cancel_restore_backup());
        on!(prefs.on_search_settings, |app, query| app
            .search_settings(&query));
        on!(prefs.on_pick_setting, |app, id, tab| app
            .pick_setting(&id, tab));
        on!(prefs.on_clear_settings_search, |app| app
            .clear_settings_search());
        let locale = ui.global::<LocalePicker>();
        on!(locale.on_search, |app, query| app.search_locale(&query));
        on!(locale.on_pick, |app, code| app.pick_locale(&code));
        on!(locale.on_close, |app| app.close_locale_picker());
        let self_test = ui.global::<SelfTest>();
        on!(self_test.on_run, |app| app.run_self_test());
        on!(self_test.on_copy, |app| app.copy_self_test());
        on!(self_test.on_close, |app| app.close_self_test());
        on!(self_test.on_closed, |app| app.self_test_closed());
        on!(on_set_speed, |app, index| app.set_speed(index as usize));
        on!(on_set_show_speed, |app, index| app
            .set_show_speed(index as usize));
        on!(on_set_close_to_tray, |app, value| app
            .set_close_to_tray(value));
        on!(on_set_albums_by_artist, |app, value| app
            .set_albums_by_artist(value));
        on!(on_set_autoplay, |app, value| app
            .update_settings(|s| s.autoplay = value));
        on!(on_set_radio_length, |app, index| {
            if let Some(&minutes) = crate::settings::RADIO_MINUTES.get(index as usize) {
                app.update_settings(|s| s.radio_max_minutes = minutes);
            }
        });
        on!(on_set_radio_songs_only, |app, value| app
            .update_settings(|s| s.radio_songs_only = value));
        on!(on_set_check_updates, |app, value| app
            .set_check_updates(value));
        on!(on_install_update, |app| app.install_update());
        on!(on_list_output_devices, |app| app.list_output_devices());
        on!(on_settings_opened, |app| {
            app.show_blocked();
            app.reset_backup_ticks();
            // Settings opened, whose Premium status the tick keeps.
            app.wake_tick();
        });
        on!(on_set_audio_cache, |app, index| app
            .set_audio_cache(index as usize));
        on!(on_clear_audio_cache, |app| app
            .show_storage(|| AudioCache::default().clear()));
        on!(on_set_output_device, |app, index| app
            .choose_output_device(index as usize));
        on!(on_remove_folder, |app, index| app
            .remove_folder(index as usize));
        on!(on_unblock_artist, |app, index| app
            .unblock_at(index as usize));
        on!(prefs.on_set_proxy, |app, address| app
            .set_proxy(ProxyChoice::Custom(&address)));
        on!(prefs.on_set_proxy_mode, |app, mode| app.set_proxy(
            if mode == 1 {
                ProxyChoice::Direct
            } else {
                ProxyChoice::System
            }
        ));
        on!(on_back_up_settings, |app| app.back_up_settings());
        on!(on_restore_settings, |app| app.restore_settings());
        ui.on_open_data_folder(|| {
            crate::platform::shell_open(crate::settings::data_dir().as_os_str());
        });
        on!(on_player_event, |app, kind, message| app
            .on_player_event(&kind, &message));
        on!(on_local_files_changed, |app| app.local_files_changed());
        on!(
            on_media_action,
            |app, action, value| match action.as_str() {
                // After a stop, Play reloads the track like the in-app button.
                "play" if app.stopped() => app.toggle_play(),
                "play" => app.set_paused(false),
                "pause" => app.set_paused(true),
                "next" => {
                    if app
                        .state
                        .borrow()
                        .queue
                        .current()
                        .is_some_and(Track::is_episode)
                    {
                        app.skip_by(30.0);
                    } else {
                        app.skip();
                    }
                }
                "previous" => {
                    if app
                        .state
                        .borrow()
                        .queue
                        .current()
                        .is_some_and(Track::is_episode)
                    {
                        app.skip_by(-15.0);
                    } else {
                        app.previous();
                    }
                }
                // The overlay works in clock time, which a Cast receiver plays at 1x.
                "seek-by" => {
                    app.seek_to(app.position() + f64::from(value) * app.effective_speed())
                }
                "seek-to" => app.seek_to(f64::from(value) * app.effective_speed()),
                "shuffle" => app.set_shuffle(value != 0.0),
                "repeat" => app.set_repeat(crate::queue::Repeat::from_index(value as i32)),
                _ => {}
            }
        );

        let api = ui.global::<ApiGlobal>();
        on!(api.on_navigate, |app, kind, id| app.open_kind(&kind, &id));
        on!(api.on_track_select, |app, section, index, shift| app
            .track_select(section as usize, index as usize, shift));
        on!(api.on_section_sort, |app, target, index| app
            .set_section_sort(&target, index as usize));
        on!(api.on_section_more, |app, route| app
            .open_section_more(&route));
        on!(api.on_jump_section, |app, index| app
            .jump_to_section(index as usize));
        on!(api.on_open_about, |app| app.open_about_text());
        on!(api.on_track_song_block_label, |app, section, index| app
            .track_song_block_label(section as usize, index as usize));
        on!(api.on_track_listened_label, |app, section, index| app
            .track_listened_label(section as usize, index as usize));
        on!(api.on_song_block_label, |app, id| app.song_block_label(&id));
        on!(api.on_track_spare_label, |app, section, index| app
            .track_spare_label(section as usize, index as usize));
        on!(api.on_spare_label, |app, id| app.song_spare_label(&id));
        on!(api.on_song_listened_label, |app, id| app
            .song_listened_label(&id));
        on!(api.on_song_action, |app, action, id| app
            .song_action(&action, &id));
        on!(api.on_folder_label, |app, kind, id| app
            .folder_label(&kind, &id));
        on!(api.on_scroll_letter, |app, fraction| app
            .scroll_letter_at(fraction));
        on!(api.on_retry_chapters, |app| app.retry_chapters());
        on!(api.on_row_art, |app, row| app
            .on_row_art(App::load_row_art, row));
        on!(api.on_queue_art, |app, row| app
            .on_row_art(App::load_queue_art, row));
        on!(api.on_related_art, |app, row| app
            .on_row_art(App::load_related_art, row));
        on!(api.on_related_song, |app, row| app
            .play_related(row as usize));
        on!(api.on_retry_related, |app| app.retry_related());
        on!(api.on_grid_lines, |app, row, first, end| app
            .on_grid_lines(row, first, end));
        on!(api.on_play_track, |app, section, index| app
            .play_from_section(section as usize, index as usize));
        on!(api.on_hover_track, |app, section, index, on| app
            .hover_track(section as usize, index as usize, on));
        on!(api.on_track_action, |app, action, section, index| app
            .track_action(&action, section as usize, index as usize));
        on!(api.on_play_card, |app, kind, id| app.play_card(
            &kind,
            id.to_string(),
            false
        ));
        on!(api.on_card_radio, |app, kind, id| app.play_card(
            &kind,
            id.to_string(),
            true
        ));
        on!(api.on_card_download, |app, kind, id| app
            .download_card(&kind, id.to_string()));
        on!(api.on_is_downloaded, |app, id, _revision| app
            .state
            .try_borrow()
            .is_ok_and(|s| s.downloads.contains(&id)));
        on!(api.on_download, |app, id, remove| app
            .download_queued(&id, remove));
        on!(api.on_header_action, |app, action| app
            .header_action(&action));
        on!(api.on_pick_filter, |app, index| app.pick_filter(index));
        on!(api.on_card_action, |app, action, kind, id| app
            .card_action(&action, &kind, &id));
        on!(api.on_block_label, |app, kind, id| app
            .block_label(app.artist_of(&kind, &id)));
        on!(api.on_pin_label, |app, kind, id| app.pin_label(&kind, &id));
        on!(api.on_track_block_label, |app, section, index| app
            .block_label(
                app.track_artist(section as usize, index as usize)
            ));
        on!(api.on_ask_song_library, |app, id| app
            .ask_song_library(id.to_string()));
        on!(api.on_toggle_song_library, |app, id| app
            .toggle_song_library(id.to_string()));
        on!(api.on_rate, |app, id, rating, before| app.rate(
            id.to_string(),
            Rating::from_index(rating),
            Rating::from_index(before)
        ));
        // Read by bindings as they draw, so it never waits on a borrow.
        on!(api.on_rated, |app, id, _revision| {
            let state = app.state.try_borrow().ok();
            let rated = state.and_then(|s| s.ratings.get(id.as_str()).copied());
            rated.map_or(-1, Rating::index)
        });
        on!(api.on_save_to_playlist, |app, id| app
            .open_playlist_picker(id.to_string()));
        on!(on_rename_playlist, |app, id, name, description| app
            .rename_playlist(id.to_string(), &name, &description));
        on!(on_delete_playlist, |app, id| app
            .delete_playlist(id.to_string()));
        on!(on_delete_upload, |app, entity| app
            .delete_upload(entity.to_string()));
        on!(on_clear_replay, |app| app.clear_replay());
        on!(on_remove_all_downloads, |app| app.remove_all_downloads());
        on!(api.on_move_track, |app, from, to, id| app.move_in_playlist(
            from as usize,
            to as usize,
            &id
        ));

        let page_sel = ui.global::<PageSelection>();
        on!(page_sel.on_cancel, |app| app.clear_page_selection());
        on!(page_sel.on_play_next, |app| app.page_select_play_next());
        on!(page_sel.on_queue, |app| app.page_select_queue());
        on!(page_sel.on_download, |app| app.page_select_download());
        on!(page_sel.on_save, |app| app.page_select_save());
        on!(page_sel.on_remove, |app| app.page_select_remove());
        on!(page_sel.on_play, |app, shuffle| app
            .page_select_play(shuffle));
        on!(page_sel.on_select_all, |app| app.page_select_all());

        let find = ui.global::<PageFind>();
        on!(find.on_search, |app, query| app.find_songs(&query));
        on!(find.on_close, |app| app.close_find());

        let upload = ui.global::<UploadBanner>();
        on!(upload.on_cancel, |app| app.cancel_upload());

        let picker = ui.global::<PlaylistPickerExtras>();
        on!(picker.on_toggle, |app, index| {
            app.toggle_playlist_pick(index as usize);
        });
        on!(picker.on_create, |app, name| app
            .create_picker_playlist(name.to_string()));
        on!(picker.on_save, |app| app.save_multi_playlist_picks());
        on!(picker.on_close, |app| app.close_playlist_picker());
        on!(picker.on_filter_changed, |app, query| app
            .filter_playlist_picker(&query));

        let credits = ui.global::<CreditsDialogState>();
        on!(credits.on_close, |app| app.close_credits());

        let versions = ui.global::<VersionsDialogState>();
        on!(versions.on_pick, |app, index| app
            .pick_version(index as usize));
        on!(versions.on_revert, |app| app.revert_version());
        on!(versions.on_close, |app| app.close_versions());

        let local_match = ui.global::<LocalMatchState>();
        on!(local_match.on_search, |app, query| app
            .search_local_match(&query));
        on!(local_match.on_pick, |app, index| app
            .pick_local_match(index as usize));
        on!(local_match.on_mark_unmatched, |app| app
            .mark_local_unmatched());
        on!(local_match.on_clear_override, |app| app
            .clear_local_match_override());
        on!(local_match.on_close, |app| app.close_local_match());

        let folder = ui.global::<FolderDialogState>();
        on!(folder.on_toggle, |app, index| app
            .folder_dialog_toggle(index as usize));
        on!(folder.on_remove_from_folder, |app| app
            .folder_dialog_remove_from_folder());
        on!(folder.on_submit_name, |app, name| app
            .folder_dialog_submit_name(&name));
        on!(folder.on_start_new_folder, |app| app
            .folder_dialog_start_new_folder());
        on!(folder.on_filter_changed, |app, text| app
            .folder_dialog_filter(&text));
        on!(folder.on_close, |app| app.close_folder_dialog());

        let about = ui.global::<AboutTextState>();
        on!(about.on_copy, |app| app.copy_about_text());
        on!(about.on_close, |app| app.close_about_text());

        let notes = ui.global::<WhatsNew>();
        on!(notes.on_close, |app| app.close_notes());
        // The parser only writes web links, and this checks again.
        notes.on_open_link(|url| {
            if let Ok(url) = url::Url::parse(&url) {
                crate::http::open_in_browser(&url);
            }
        });

        let dedup = ui.global::<ConfirmDedupState>();
        on!(dedup.on_confirm, |app| app.confirm_dedup());
        on!(dedup.on_close, |app| app.close_dedup());

        let stats = ui.global::<StatsDialogState>();
        on!(stats.on_copy, |app| app.copy_stats());
        on!(stats.on_close, |app| app.close_stats());
        on!(stats.on_closed, |app| app.stats_closed());

        let lyrics_search = ui.global::<LyricsSearchState>();
        on!(lyrics_search.on_search, |app| app.run_lyrics_search());
        on!(lyrics_search.on_pick, |app, index| app
            .pick_lyrics_search(index as usize));
        on!(lyrics_search.on_close, |app| app.close_lyrics_search());
        on!(lyrics_search.on_closed, |app| app.lyrics_search_closed());

        let palette = ui.global::<CommandPalette>();
        on!(palette.on_show, |app| app.show_palette());
        on!(palette.on_edited, |app, text| app.palette_edited(&text));
        on!(palette.on_used, |app, item| app.palette_used(&item));
        on!(palette.on_closed, |app| app.palette_closed());

        let cast = ui.global::<CastState>();
        on!(cast.on_open_picker, |app| app.open_cast_picker());
        on!(cast.on_close_picker, |app| app.close_cast_picker());
        on!(cast.on_pick_device, |app, id| app.pick_cast_device(&id));
        on!(cast.on_stop_casting, |app| app.stop_casting());
    }

    /// The sidebar's and palette's pages and actions, by name.
    pub(super) fn go(self: &Rc<Self>, nav: &str) {
        match nav {
            "home" => self.navigate(Route::Home, true),
            "explore" => self.navigate(Route::Explore, true),
            "library" => self.navigate(Route::Library, true),
            "history" => self.navigate(Route::History, true),
            "downloads" => self.navigate(Route::Downloads, true),
            "local" => self.navigate(Route::LocalFiles, true),
            "release-radar" => self.navigate(Route::ReleaseRadar, true),
            "replay" => self.navigate(Route::Replay(ReplayPeriod::Month(this_month())), true),
            "uploads" => self.navigate(Route::Uploads(UploadList::Songs), true),
            "uploaded-albums" => self.navigate(Route::Uploads(UploadList::Albums), true),
            "uploaded-artists" => self.navigate(Route::Uploads(UploadList::Artists), true),
            "new-playlist" => self.open_new_playlist_dialog(),
            "new-folder" => self.open_new_folder_dialog(),
            "add-folder" => self.add_folder(),
            "import-file" => self.import_from_file(),
            "import-spotify" => self.import_from_spotify(),
            _ => self.reload(),
        }
    }

    /// A card's or palette entry's page by its kind, or a song card played.
    pub(super) fn open_kind(self: &Rc<Self>, kind: &str, id: &str) {
        let id = id.to_owned();
        if kind == "song" {
            return self.play_song_card(&id);
        }
        let route = match kind {
            "album" => Route::Album(id),
            "playlist" => Route::Playlist(id),
            "artist" => Route::Artist(id),
            "genre" => Route::Genre(id),
            "podcast" => Route::Podcast(id),
            "folder" => Route::Folder(id),
            "local-playlist" => Route::LocalPlaylist(id),
            "release-radar" => Route::ReleaseRadar,
            "replay" => Route::Replay(ReplayPeriod::Month(this_month())),
            "uploads" => Route::Uploads(UploadList::Songs),
            "uploaded-albums" => Route::Uploads(UploadList::Albums),
            "uploaded-artists" => Route::Uploads(UploadList::Artists),
            _ => return,
        };
        self.navigate(route, true);
    }
}
