//! The main window going to the tray and back, its taskbar buttons, song
//! toasts, starting at sign-in, launch commands, and quitting.

use std::{
    rc::Rc,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use slint::{
    CloseRequestResponse, ComponentHandle, Timer,
    winit_030::{WinitWindowAccessor, winit::window::Window},
};
#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::{HWND, RECT},
    Graphics::Dwm::{
        DWMWA_CLOAKED, DWMWA_TRANSITIONS_FORCEDISABLED, DwmGetWindowAttribute,
        DwmSetWindowAttribute,
    },
    UI::WindowsAndMessaging::{
        GW_HWNDPREV, GWL_EXSTYLE, GetForegroundWindow, GetWindow, GetWindowLongW, GetWindowRect,
        IsIconic, IsWindowVisible, WS_EX_LAYERED, WS_EX_TRANSPARENT,
    },
};

use super::App;
use crate::{
    Api as ApiGlobal, AppWindow, CastState, Icons, SettingsExtras,
    api::{Rating, Route},
    i18n::tr,
    images,
    launch::{Command, Link},
    platform::{
        autostart::Autostart,
        thumbbar::ThumbBar,
        toast,
        tray::{Action, MenuState, Tray},
    },
    settings::KeepScreenOn,
};

/// How long the window stays minimised before the artwork cache shrinks to
/// what a hidden window needs; going to the tray shrinks it at once.
const TRIM_ARTWORK_AFTER: Duration = Duration::from_secs(10);
/// Going to the tray, the frame that drops the GPU surface is drawn by then.
const HIDE_AFTER: Duration = Duration::from_millis(100);
/// Skipping through songs faster than this toasts only the last.
const SONG_TOAST_AFTER: Duration = Duration::from_millis(300);
/// A small icon's side at 100% scaling.
const SMALL_ICON: f32 = 16.0;
/// How long the cursor sits still over the full player before it hides.
const HIDE_CURSOR_AFTER: Duration = Duration::from_millis(2500);

/// Off, going to the tray and back is immediate. Only DWM animates a window's
/// show and hide, so other desktops have nothing to switch off.
#[cfg(not(windows))]
fn set_animated(_window: &Window, _on: bool) {}

/// Off, going to the tray and back is immediate.
#[cfg(windows)]
fn set_animated(window: &Window, on: bool) {
    let Some(hwnd) = crate::hwnd(window) else {
        return;
    };
    let disabled = i32::from(!on);
    // SAFETY: `hwnd` is this live window's; the BOOL is read from `disabled`,
    // which outlives the call.
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_TRANSITIONS_FORCEDISABLED as u32,
            (&raw const disabled).cast(),
            size_of::<i32>() as u32,
        )
    };
}

/// The taskbar buttons' icon side at the window's scale.
fn icon_size(scale: f32) -> u32 {
    (SMALL_ICON * scale).round() as u32
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PowerTransition {
    EnterSaver,
    LeaveUnmetered,
    LeaveMetered,
}

/// What Battery Saver turning on or off means; asks about a metered network only when leaving it.
fn power_transition(
    was_saving: bool,
    saving: bool,
    metered: impl FnOnce() -> bool,
) -> Option<PowerTransition> {
    if was_saving == saving {
        return None;
    }
    Some(if saving {
        PowerTransition::EnterSaver
    } else if !metered() {
        PowerTransition::LeaveUnmetered
    } else {
        PowerTransition::LeaveMetered
    })
}

/// Asks DWM about cloaking only while the Cast picker is open.
fn should_close_cast_for_cloak(picker_open: bool, cloaked: impl FnOnce() -> bool) -> bool {
    picker_open && cloaked()
}

/// Whether to hold the display awake; asks Windows about the window only when all else says yes.
fn want_screen_on(
    mode: KeepScreenOn,
    held_back: bool,
    playing: bool,
    full_player: bool,
    lyrics_shown: bool,
    shown: impl FnOnce() -> bool,
    cloaked: impl FnOnce() -> bool,
) -> bool {
    let surface = match mode {
        KeepScreenOn::Never => return false,
        KeepScreenOn::Player => full_player,
        KeepScreenOn::Lyrics => lyrics_shown,
        KeepScreenOn::Both => full_player || lyrics_shown,
    };
    !held_back && playing && surface && shown() && !cloaked()
}

pub(super) fn is_shown(ui: &AppWindow) -> bool {
    ui.window().is_visible() && !crate::is_minimized(ui)
}

#[cfg(windows)]
fn hwnd_is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    // SAFETY: `hwnd` is a non-null Win32 window handle; DWM writes one DWORD into
    // `cloaked`, which outlives the call.
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED as u32,
            (&raw mut cloaked).cast(),
            size_of::<u32>() as u32,
        )
    };
    hr >= 0 && cloaked != 0
}

#[cfg(windows)]
fn rect_contains(outer: &RECT, inner: &RECT) -> bool {
    outer.left <= inner.left
        && outer.top <= inner.top
        && outer.right >= inner.right
        && outer.bottom >= inner.bottom
}

/// Cloaked, as on another virtual desktop, which neither hides nor minimises
/// it. No desktop off Windows reports this, so a window counted as visible
/// here is one the compositor throttles if nobody can see it.
#[cfg(not(windows))]
pub(super) fn is_cloaked(_ui: &AppWindow) -> bool {
    false
}

/// Cloaked, as on another virtual desktop, which neither hides nor minimises it.
#[cfg(windows)]
pub(super) fn is_cloaked(ui: &AppWindow) -> bool {
    ui.window()
        .with_winit_window(|window| {
            let hwnd = crate::hwnd(window)?;
            Some(hwnd_is_cloaked(hwnd))
        })
        .flatten()
        .unwrap_or(false)
}

/// Whether another window covers Lily's. Off Windows the compositor keeps no
/// list Lily may read, so a window that is shown counts as seen; the
/// compositor stops sending frames to a covered one anyway.
#[cfg(not(windows))]
pub(in crate::app) fn is_occluded(_ui: &AppWindow) -> bool {
    false
}

/// True when any single opaque higher top-level window completely covers Lily's window rect.
#[cfg(windows)]
pub(in crate::app) fn is_occluded(ui: &AppWindow) -> bool {
    const MAX_WALK: usize = 64;
    let Some(hwnd) = ui.window().with_winit_window(crate::hwnd).flatten() else {
        return false;
    };
    let mut own = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: `hwnd` is this live window's handle and `own` is a valid stack `RECT`.
    let got_own = unsafe { GetWindowRect(hwnd, &raw mut own) };
    if got_own == 0 || own.right <= own.left || own.bottom <= own.top {
        return false;
    }
    let mut cur = hwnd;
    for _ in 0..MAX_WALK {
        // SAFETY: `cur` is a non-null HWND from `crate::hwnd` or the previous `GetWindow` step.
        cur = unsafe { GetWindow(cur, GW_HWNDPREV) };
        if cur.is_null() {
            break;
        }
        // SAFETY: `cur` is non-null; `IsWindowVisible` only queries window flags.
        let visible = unsafe { IsWindowVisible(cur) };
        if visible == 0 {
            continue;
        }
        // SAFETY: `cur` is non-null; `IsIconic` only queries window state.
        let iconic = unsafe { IsIconic(cur) };
        if iconic != 0 || hwnd_is_cloaked(cur) {
            continue;
        }
        // SAFETY: `cur` is non-null; `GetWindowLongW` only reads extended style bits.
        let ex_style = unsafe { GetWindowLongW(cur, GWL_EXSTYLE) } as u32;
        if ex_style & (WS_EX_LAYERED | WS_EX_TRANSPARENT) != 0 {
            continue;
        }
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        // SAFETY: `cur` is non-null and `rect` is a valid stack `RECT`.
        let got_rect = unsafe { GetWindowRect(cur, &raw mut rect) };
        if got_rect != 0 && rect_contains(&rect, &own) {
            return true;
        }
    }
    false
}

impl App {
    pub(super) fn attach_tray(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        let ui = self.ui.clone();
        let tray = Tray::new(
            move |action| {
                if let Some(app) = weak.upgrade() {
                    app.tray_action(action);
                }
            },
            move || {
                ui.upgrade()
                    .map(|ui| MenuState {
                        shown: is_shown(&ui),
                        mini_open: ui.get_mini_open(),
                        playing: ui.global::<ApiGlobal>().get_is_playing(),
                        has_track: ui.get_has_track(),
                    })
                    .unwrap_or_default()
            },
        );
        if let Some(tray) = tray {
            tray.set_visible(self.state.borrow().settings.close_to_tray);
            let _ = self.tray.set(tray);
        }
    }

    pub(super) fn set_close_to_tray(&self, on: bool) {
        self.update_settings(|s| s.close_to_tray = on);
        if let Some(tray) = self.tray.get() {
            tray.set_visible(on);
        }
    }

    /// Whether closing, or starting at sign-in, leaves Lily in the tray.
    fn in_tray(&self) -> bool {
        self.state.borrow().settings.close_to_tray && self.tray.get().is_some()
    }

    /// Started at sign-in to the tray; it stays minimised when there's no tray icon.
    pub fn start_in_tray(self: &Rc<Self>) {
        if self.in_tray() {
            self.hide_to_tray();
        }
    }

    fn tray_action(self: &Rc<Self>, action: Action) {
        match action {
            Action::Toggle if is_shown(&self.ui()) => self.hide_to_tray(),
            Action::ShowHide if self.in_front() => {
                if self.in_tray() {
                    self.hide_to_tray();
                } else {
                    // No tray icon to come back from, so just minimise.
                    self.ui()
                        .window()
                        .with_winit_window(|window| window.set_minimized(true));
                }
            }
            Action::Toggle | Action::ShowHide | Action::Show => self.show_window(),
            // Signing in again shouldn't pop up a copy already running.
            Action::Launch(Command::Autostart(_)) => {}
            // These act on what's playing, so they leave the window where it is.
            Action::Launch(command @ (Command::Like | Command::Sleep(_))) => self.launch(command),
            Action::Launch(command) => {
                self.show_window();
                self.launch(command);
            }
            Action::MiniPlayer => self.toggle_mini_player(),
            Action::PlayPause => self.toggle_play(),
            Action::Next => self.skip(),
            Action::Previous => self.previous(),
            Action::Volume(up) => self.step_volume(up),
            Action::Quit => self.quit(),
            Action::EndSession => {
                crate::update::cancel_pending();
                // Windows ends the process about 5 s in, so edits get less.
                self.quit_within(Duration::from_secs(1));
            }
            Action::SettingChanged => {
                self.follow_system_look();
                self.redraw_thumbbar(self.ui().window().scale_factor());
            }
            Action::PowerChanged => self.power_changed(),
        }
    }

    pub(super) fn main_hwnd(&self) -> Option<*mut std::ffi::c_void> {
        self.ui().window().with_winit_window(crate::hwnd).flatten()
    }

    /// Shown and holding the keyboard.
    #[cfg(not(windows))]
    pub(super) fn in_front(&self) -> bool {
        // A compositor tells an app whether its window has the keyboard, but
        // not which window is in front, and focus is what the callers mean.
        is_shown(&self.ui())
            && self
                .ui()
                .window()
                .with_winit_window(|window| window.has_focus())
                .unwrap_or(false)
    }

    /// Shown and holding the keyboard.
    #[cfg(windows)]
    pub(super) fn in_front(&self) -> bool {
        // SAFETY: no arguments; it only reads which window is in front.
        let front = unsafe { GetForegroundWindow() };
        is_shown(&self.ui()) && self.main_hwnd() == Some(front)
    }

    pub(super) fn attach_thumbbar(self: &Rc<Self>, ui: &AppWindow) {
        let Some(hwnd) = self.main_hwnd() else {
            return;
        };
        let icons = ui.global::<Icons>();
        let glyphs = [
            icons.get_previous(),
            icons.get_play(),
            icons.get_pause(),
            icons.get_next(),
        ]
        .map(String::from);
        let weak = Rc::downgrade(self);
        let size = icon_size(ui.window().scale_factor());
        let bar = ThumbBar::new(hwnd, glyphs, size, move |action| {
            if let Some(app) = weak.upgrade() {
                app.tray_action(action);
            }
        });
        if let Some(bar) = bar {
            let _ = self.thumbbar.set(bar);
            self.sync_thumbbar();
        }
    }

    pub(super) fn sync_thumbbar(&self) {
        if let Some(bar) = self.thumbbar.get() {
            let ui = self.ui();
            bar.set_state(
                ui.get_has_track(),
                ui.global::<ApiGlobal>().get_is_playing(),
            );
        }
    }

    /// As the window moves to a screen of another scale, or the taskbar's colour changes.
    pub fn redraw_thumbbar(&self, scale: f32) {
        if let Some(bar) = self.thumbbar.get() {
            bar.redraw(icon_size(scale));
        }
    }

    /// Toasts the new song once skipping settles, when it's on. A portable copy
    /// has no Start-menu shortcut with Lily's app ID, so Windows may drop them.
    pub(super) fn announce_song(self: &Rc<Self>) {
        if !self.state.borrow().settings.song_notifications
            || crate::update::kind() == crate::update::Kind::Portable
        {
            return;
        }
        let generation = self.song_toast_gen.fetch_add(1, Ordering::Relaxed) + 1;
        self.after(&self.song_toast_timer, SONG_TOAST_AFTER, move |app| {
            app.toast_song(generation)
        });
    }

    /// Only while Lily is out of sight: the window unfocused, the mini player shut.
    fn toast_song(&self, generation: u64) {
        // It may have been turned off while the timer ran.
        if !self.state.borrow().settings.song_notifications {
            return;
        }
        if self.in_front() || self.ui().get_mini_open() {
            return;
        }
        let Some((title, artist, thumb)) = self.state.borrow().queue.current().map(|track| {
            (
                track.title.clone(),
                track.artist_names(),
                track.thumb.clone(),
            )
        }) else {
            return;
        };
        let latest = Arc::clone(&self.song_toast_gen);
        self.rt.spawn_blocking(move || {
            // The cover the media overlay was given, already on disk.
            let cover = thumb.as_deref().and_then(images::cached_file);
            if latest.load(Ordering::Relaxed) == generation {
                toast::show(&title, &artist, cover.as_deref());
            }
        });
    }

    /// Read as Settings opens, as Task Manager can change it too.
    pub(super) fn show_autostart(&self) {
        let choice = Autostart::read();
        let index = Autostart::ALL.iter().position(|&c| c == choice);
        self.ui()
            .global::<SettingsExtras>()
            .set_launch_at_sign_in(index.unwrap_or_default() as i32);
    }

    pub(super) fn set_autostart(&self, index: i32) {
        if let Some(&choice) = Autostart::ALL.get(index as usize)
            && choice != Autostart::read()
            && let Err(e) = choice.write()
        {
            log::warn!("could not change starting at sign-in: {e}");
        }
        self.show_autostart();
    }

    fn power_changed(self: &Rc<Self>) {
        let saving = crate::platform::battery_saver();
        let was_saving = self.saving_power.replace(saving);
        let Some(transition) =
            power_transition(was_saving, saving, crate::platform::network::metered)
        else {
            return;
        };
        self.sync_keep_screen_on();
        match transition {
            PowerTransition::EnterSaver => {
                self.stop_motion();
                self.forget_guess();
                self.cancel_prefetches(None);
                self.state
                    .borrow_mut()
                    .sung_fetching
                    .retain(|_, (network, handle)| {
                        if *network {
                            handle.abort();
                            false
                        } else {
                            true
                        }
                    });
                self.cancel_non_episode_replays();
                self.stop_quiet_download();
            }
            PowerTransition::LeaveUnmetered | PowerTransition::LeaveMetered => {
                self.refresh_motion();
                if transition == PowerTransition::LeaveUnmetered {
                    self.prefetch_next();
                } else {
                    self.prefetch_sung();
                }
                self.load_replays();
                self.download_update_quietly();
            }
        }
    }

    /// What a launch asked for, this copy's own or a second one's.
    pub fn launch(self: &Rc<Self>, command: Command) {
        let ui = self.ui();
        match command {
            Command::Search(query) => {
                // The full player hides the search box.
                ui.set_full_player(false);
                self.close_cast_picker();
                if query.is_empty() {
                    // No page opens, which would close the Replay range picker itself.
                    self.dismiss_replay_range();
                    ui.invoke_focus_search();
                } else {
                    self.search(&query);
                }
            }
            Command::Downloads => {
                ui.set_full_player(false);
                self.close_cast_picker();
                self.navigate(Route::Downloads, true);
            }
            Command::Play(None) if !ui.get_has_track() => self.toast(tr!("Nothing is queued")),
            Command::Play(None) => {
                if self.stopped() || self.is_paused() {
                    self.toggle_play();
                }
            }
            Command::Play(Some(link)) => self.open_link(link),
            Command::LikedSongs if !ui.global::<ApiGlobal>().get_signed_in() => {
                self.toast(tr!("Sign in to play your liked music."));
            }
            Command::LikedSongs => self.play_card("playlist", "LM".into(), false),
            Command::ShuffleDownloads => {
                let tracks = self.state.borrow().downloads.tracks();
                self.play_tracks(tracks, true);
            }
            // Signed in and not a local file, and never on a liked song, as liking again unlikes.
            Command::Like => {
                let api = ui.global::<ApiGlobal>();
                let before = self.playing_rating();
                if before != Rating::Like
                    && api.get_signed_in()
                    && !api.get_playing_local()
                    && let Some(id) = self.playing_id()
                {
                    self.rate(id, Rating::Like, before);
                }
            }
            Command::Sleep(_) if !ui.get_has_track() => self.toast(tr!("Nothing is queued")),
            Command::Sleep(minutes) => self.set_sleep(minutes as i32),
            Command::Show | Command::Autostart(_) => {}
        }
    }

    /// Plays a song from where its link says, or opens a page's.
    pub(super) fn open_link(self: &Rc<Self>, link: Link) {
        match link {
            Link::Song(id, start) => self.play_song(id, start),
            Link::Page(route) => {
                self.ui().set_full_player(false);
                self.close_cast_picker();
                self.navigate(route, true);
            }
        }
    }

    pub fn close_requested(self: &Rc<Self>) -> CloseRequestResponse {
        if self.in_tray() {
            self.hide_to_tray();
            CloseRequestResponse::KeepWindowShown
        } else {
            self.quit();
            CloseRequestResponse::HideWindow
        }
    }

    /// Holds the display awake while the chosen surface shows a playing song;
    /// run on each change that could flip it, never on a timer.
    pub(crate) fn sync_keep_screen_on(&self) {
        let mode = self.state.borrow().settings.keep_screen_on;
        let ui = self.ui();
        let want = want_screen_on(
            mode,
            self.saving_power.get() || self.hidden_paused.get(),
            ui.global::<ApiGlobal>().get_is_playing(),
            ui.get_full_player(),
            ui.get_lyrics_shown(),
            || is_shown(&ui),
            || is_cloaked(&ui),
        );
        if self.screen_awake.replace(want) != want {
            crate::platform::keep_screen_on(want);
        }
    }

    /// Stops hidden timers, animated art, transient pickers, the wake lock and lyrics checks.
    fn pause_hidden_work(self: &Rc<Self>) {
        self.hidden_paused.set(true);
        self.sync_tick_interval();
        self.lyric_timer.stop();
        self.pause_related_hidden();
        self.pause_motion_hidden();
        self.stop_lyrics_pass();
        self.stop_lyric_preview();
        self.pause_story_hidden(true);
        self.set_story_soundtrack_backgrounded(true);
        self.close_cast_picker();
        self.dismiss_replay_range();
        self.sync_keep_screen_on();
    }

    /// Closes Cast discovery once DWM cloaks the window onto another virtual desktop.
    pub(in crate::app) fn close_cast_if_cloaked(&self) {
        let ui = self.ui();
        if should_close_cast_for_cloak(ui.global::<CastState>().get_open(), || is_cloaked(&ui)) {
            self.close_cast_picker();
        }
    }

    /// Restarts artwork, motion, lyrics, replays, lyric preview and the wake lock once visible again.
    fn restore_visible_work(self: &Rc<Self>) {
        let needs_restore = self.hidden_paused.replace(false) || self.art_hidden.get();
        self.sync_keep_screen_on();
        if !needs_restore {
            return;
        }
        self.hide_art(false);
        self.sync_tick_interval();
        self.resume_motion();
        self.restore_lyrics();
        self.sync_visible_playback();
        self.load_related();
        self.load_replays();
        self.sync_lyric_preview();
        self.pause_story_hidden(false);
        self.set_story_soundtrack_backgrounded(false);
        self.arm_idle_trim();
        // The tick ignores an open Settings while hidden, so its status may be stale.
        if self.ui().get_settings_open() {
            self.wake_tick();
        }
    }

    /// Minimised first, as a hidden window draws no frame for the renderer to
    /// drop its GPU surface on, and hidden once that frame is drawn.
    fn hide_to_tray(self: &Rc<Self>) {
        let ui = self.ui();
        // Now, as quitting may never come, as when Windows shuts down.
        self.save_geometry(&ui);
        self.pause_hidden_work();
        self.hide_pending.set(true);
        ui.window().with_winit_window(|window| {
            set_animated(window, false);
            window.set_minimized(true);
        });
        let weak = Rc::downgrade(self);
        Timer::single_shot(HIDE_AFTER, move || {
            let Some(app) = weak.upgrade() else { return };
            let ui = app.ui();
            if !crate::is_minimized(&ui) {
                app.cancel_hide();
            } else if app.hide_pending.take() {
                let _ = ui.hide();
                app.trim_hidden();
            }
        });
    }

    /// Run as the window resizes, which minimising and restoring it are.
    pub fn window_resized(self: &Rc<Self>) {
        let ui = self.ui();
        let minimised = crate::is_minimized(&ui);
        if !minimised {
            self.close_cast_if_cloaked();
        }
        let api = ui.global::<ApiGlobal>();
        if api.get_minimised() == minimised {
            return;
        }
        api.set_minimised(minimised);
        self.sync_eq();
        if minimised {
            self.pause_hidden_work();
            // Going to the tray minimises first, so this covers it too.
            self.save_replay_on_hide();
            // The patched renderer drops its GPU surface on this frame. Asked
            // of winit, as Slint drops its own requests while one is pending.
            ui.window()
                .with_winit_window(|window| window.request_redraw());
            // Not at once, so a quick look elsewhere doesn't cost Back its art.
            self.after(&self.art_trim_timer, TRIM_ARTWORK_AFTER, |app| {
                app.trim_hidden()
            });
            return;
        }
        self.art_trim_timer.stop();
        self.cancel_hide();
        self.restore_visible_work();
        // Some drivers show a blank window after restoring until something
        // repaints, so repaint now and after the restore animation, which
        // can swallow frames.
        for delay in [0, 150, 500] {
            let weak = ui.as_weak();
            Timer::single_shot(Duration::from_millis(delay), move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_repaint_flip(!ui.get_repaint_flip());
                    // Frames skipped while minimised leave Slint's redraw
                    // tracker dirty, so a property change alone asks for no
                    // frame.
                    ui.window().request_redraw();
                }
            });
        }
    }

    // Shrinks idle state collections and drops the local library unless Local files or own FLACs need it.
    pub(super) fn shrink_idle_state(&self, playing: bool, hidden: bool) {
        let keep_local = {
            let mut state = self.state.borrow_mut();
            state.shrink_idle(playing, hidden);
            state.route == Route::LocalFiles || state.settings.own_flacs
        };
        if !keep_local && let Ok(mut local) = self.local.try_lock() {
            *local = None;
        }
        if hidden || !self.ui().get_hp_open() {
            crate::autoeq::trim_cache();
        }
        if let Ok(mut grid) = self.grid_lines.try_borrow_mut() {
            grid.shrink_to_fit();
        }
        if let Ok(mut handles) = self.prefetch_handles.try_borrow_mut() {
            handles.shrink_to_fit();
        }
        if let Ok(mut checked) = self.embedded_cover_checked.try_borrow_mut() {
            checked.shrink_to_fit();
        }
        if let Ok(mut queued) = self.download_queued_ids.try_borrow_mut() {
            queued.shrink_to_fit();
        }
    }

    /// Drops idle art, caches, transient pickers and helpers once hidden, then trims the heap.
    fn trim_hidden(self: &Rc<Self>) {
        self.art_trim_timer.stop();
        let ui = self.ui();
        if is_shown(&ui) {
            return;
        }
        self.idle_trim_timer.stop();
        self.close_cast_picker();
        self.hide_art(true);
        if !self.accounts_tab_shown() {
            *self.channels.borrow_mut() = None;
        }
        crate::images::trim_idle();
        self.api.trim_caches();
        self.player.trim_idle();
        crate::streams::evict_po_tokens();
        crate::settings::Replay::drop_cached();
        if !ui.get_lyrics_shown() {
            self.leave_lyrics();
        }
        let playing = ui.global::<ApiGlobal>().get_is_playing();
        self.shrink_idle_state(playing, true);
        if !playing {
            crate::streams::evict_solver();
            crate::streams::evict_player();
        }
        crate::platform::trim_heap();
    }

    /// The window came back before reaching the tray, as from its taskbar button.
    fn cancel_hide(&self) {
        if self.hide_pending.take() {
            self.ui()
                .window()
                .with_winit_window(|window| set_animated(window, true));
        }
    }

    pub(super) fn show_window(self: &Rc<Self>) {
        let ui = self.ui();
        self.art_trim_timer.stop();
        self.hide_pending.set(false);
        if !ui.window().is_visible() {
            let _ = ui.show();
        }
        ui.window().with_winit_window(|window| {
            window.set_minimized(false);
            window.focus_window();
            set_animated(window, true);
        });
        self.restore_visible_work();
    }

    pub fn quit(&self) {
        self.quit_within(super::undo::WAIT);
    }

    /// Quits, giving edits on their way to YouTube up to `undo_wait`.
    fn quit_within(&self, undo_wait: Duration) {
        if self.quit_done.replace(true) {
            return;
        }
        self.close_mini_player();
        let ui = self.ui();
        self.save_geometry(&ui);
        // Gone at once, rather than left frozen while the app winds down.
        let _ = ui.hide();
        self.shutdown(undo_wait);
        let _ = slint::quit_event_loop();
    }

    /// Run on each pointer move or press: shows the cursor, and over the full
    /// player times how long it then sits still.
    pub fn pointer_active(self: &Rc<Self>) {
        if self.cursor_hidden.take() {
            self.set_cursor_visible(true);
        }
        if !self.ui().get_full_player() {
            return;
        }
        self.cursor_moved.set(Instant::now());
        // Armed once and topped up as it fires, rather than restarted per move.
        if !self.cursor_timer.running() {
            self.after(
                &self.cursor_timer,
                HIDE_CURSOR_AFTER,
                Self::hide_resting_cursor,
            );
        }
    }

    fn hide_resting_cursor(self: &Rc<Self>) {
        let ui = self.ui();
        if !ui.get_full_player() {
            return;
        }
        let left = HIDE_CURSOR_AFTER.saturating_sub(self.cursor_moved.get().elapsed());
        if !left.is_zero() {
            return self.after(&self.cursor_timer, left, Self::hide_resting_cursor);
        }
        if ui.get_cursor_rests() && is_shown(&ui) {
            self.cursor_hidden.set(true);
            self.set_cursor_visible(false);
        }
    }

    /// The full player closed: no timer left running, and the cursor back.
    pub(super) fn show_cursor(&self) {
        self.cursor_timer.stop();
        if self.cursor_hidden.take() {
            self.set_cursor_visible(true);
        }
    }

    fn set_cursor_visible(&self, visible: bool) {
        self.ui()
            .window()
            .with_winit_window(|window| window.set_cursor_visible(visible));
    }

    fn save_geometry(&self, ui: &AppWindow) {
        let before = self.state.borrow().settings.window;
        let window = crate::current_geometry(ui, before);
        if window == before {
            return;
        }
        self.update_settings(|s| s.window = window);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power_transition_ignores_unchanged_state_without_checking_network() {
        assert_eq!(
            power_transition(false, false, || panic!(
                "unchanged off should not check metered"
            )),
            None
        );
        assert_eq!(
            power_transition(true, true, || panic!(
                "unchanged on should not check metered"
            )),
            None
        );
    }

    #[test]
    fn power_transition_entering_saver_skips_network_check() {
        assert_eq!(
            power_transition(false, true, || panic!(
                "entering saver should not check metered"
            )),
            Some(PowerTransition::EnterSaver)
        );
    }

    #[test]
    fn power_transition_leaving_saver_distinguishes_metered_network() {
        assert_eq!(
            power_transition(true, false, || false),
            Some(PowerTransition::LeaveUnmetered)
        );
        assert_eq!(
            power_transition(true, false, || true),
            Some(PowerTransition::LeaveMetered)
        );
    }

    #[test]
    fn cloak_check_skips_dwm_probe_when_cast_picker_is_closed() {
        assert!(!should_close_cast_for_cloak(false, || panic!(
            "closed Cast picker should not probe DWM"
        )));
        assert!(!should_close_cast_for_cloak(true, || false));
        assert!(should_close_cast_for_cloak(true, || true));
    }

    #[test]
    fn want_screen_on_truth_table_covers_all_modes_and_surfaces() {
        let surfaces = [(false, false), (true, false), (false, true), (true, true)];
        let cases = [
            (KeepScreenOn::Never, [false, false, false, false]),
            (KeepScreenOn::Player, [false, true, false, true]),
            (KeepScreenOn::Lyrics, [false, false, true, true]),
            (KeepScreenOn::Both, [false, true, true, true]),
        ];
        for (mode, expected) in cases {
            for ((full_player, lyrics_shown), want) in surfaces.into_iter().zip(expected) {
                assert_eq!(
                    want_screen_on(
                        mode,
                        false,
                        true,
                        full_player,
                        lyrics_shown,
                        || true,
                        || false
                    ),
                    want,
                    "mode={mode:?} full_player={full_player} lyrics_shown={lyrics_shown}"
                );
            }
        }
    }

    #[test]
    fn want_screen_on_respects_battery_saver_playback_visibility_and_cloaking() {
        for mode in [
            KeepScreenOn::Player,
            KeepScreenOn::Lyrics,
            KeepScreenOn::Both,
        ] {
            assert!(want_screen_on(
                mode,
                false,
                true,
                true,
                true,
                || true,
                || false
            ));
            assert!(!want_screen_on(
                mode,
                true,
                true,
                true,
                true,
                || true,
                || false
            ));
            assert!(!want_screen_on(
                mode,
                false,
                false,
                true,
                true,
                || true,
                || false
            ));
            assert!(!want_screen_on(
                mode,
                false,
                true,
                true,
                true,
                || false,
                || false
            ));
            assert!(!want_screen_on(
                mode,
                false,
                true,
                true,
                true,
                || true,
                || true
            ));
        }
    }

    #[test]
    fn want_screen_on_short_circuits_win32_and_dwm_probes() {
        let no_shown = || -> bool { panic!("should not probe window visibility") };
        let no_cloak = || -> bool { panic!("should not probe DWM cloak state") };
        assert!(!want_screen_on(
            KeepScreenOn::Never,
            false,
            true,
            true,
            true,
            no_shown,
            no_cloak
        ));
        assert!(!want_screen_on(
            KeepScreenOn::Both,
            true,
            true,
            true,
            true,
            no_shown,
            no_cloak
        ));
        assert!(!want_screen_on(
            KeepScreenOn::Both,
            false,
            false,
            true,
            true,
            no_shown,
            no_cloak
        ));
        assert!(!want_screen_on(
            KeepScreenOn::Player,
            false,
            true,
            false,
            true,
            no_shown,
            no_cloak
        ));
        assert!(!want_screen_on(
            KeepScreenOn::Lyrics,
            false,
            true,
            true,
            false,
            no_shown,
            no_cloak
        ));
        assert!(!want_screen_on(
            KeepScreenOn::Both,
            false,
            true,
            true,
            true,
            || false,
            no_cloak
        ));
    }

    /// Windows' rectangles, and the occlusion walk that uses them, are
    /// Windows' own; off it there is no such walk to test.
    #[cfg(windows)]
    #[test]
    fn rect_contains_checks_full_occlusion() {
        let own = RECT {
            left: 100,
            top: 100,
            right: 900,
            bottom: 700,
        };
        assert!(rect_contains(&own, &own));
        assert!(rect_contains(
            &RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            &own
        ));
        // partial overlap on any edge does not occlude the window
        assert!(!rect_contains(
            &RECT {
                left: 101,
                top: 100,
                right: 900,
                bottom: 700,
            },
            &own
        ));
        assert!(!rect_contains(
            &RECT {
                left: 100,
                top: 100,
                right: 899,
                bottom: 700,
            },
            &own
        ));
    }
}
