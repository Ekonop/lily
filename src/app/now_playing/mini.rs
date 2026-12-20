//! The mini player, made as it opens and dropped as it closes, so it holds no
//! GPU surface while closed.

use std::{cell::Cell, rc::Rc, time::Duration};

use slint::{
    CloseRequestResponse, ComponentHandle, PhysicalPosition, TimerMode,
    winit_030::{
        EventResult, WinitWindowAccessor,
        winit::{
            event::WindowEvent,
            window::{WindowAttributes, WindowLevel},
        },
    },
};
#[cfg(windows)]
use slint::winit_030::winit::platform::windows::{CornerPreference, WindowAttributesExtWindows};
#[cfg(windows)]
use windows_sys::Win32::UI::WindowsAndMessaging::{SW_SHOWNOACTIVATE, ShowWindow};

use crate::app::App;
use crate::{Api as ApiGlobal, MiniPlayer, Theme, api::Rating};

thread_local! {
    /// Set while the mini player's window is made, as `main`'s attributes
    /// hook can't otherwise tell it apart.
    static MAKING: Cell<bool> = const { Cell::new(false) };
}

/// Above other windows, off the taskbar, and rounded as framed windows are.
pub fn window_attributes(attributes: WindowAttributes) -> WindowAttributes {
    if !MAKING.get() {
        return attributes;
    }
    let attributes = attributes.with_window_level(WindowLevel::AlwaysOnTop);
    // Which panel a window is listed in, and how its corners are cut, belong
    // to the window manager off Windows.
    #[cfg(windows)]
    let attributes = attributes
        .with_skip_taskbar(true)
        .with_corner_preference(CornerPreference::Round);
    attributes
}

impl App {
    pub(in crate::app) fn toggle_mini_player(self: &Rc<Self>) {
        if self.mini.borrow().is_some() {
            self.close_mini_player();
        } else {
            self.open_mini();
        }
    }

    fn open_mini(self: &Rc<Self>) {
        MAKING.set(true);
        let mini = MiniPlayer::new().and_then(|mini| {
            if let Some((x, y)) = self.state.borrow().settings.mini_position
                && self.on_screen(x, y)
            {
                mini.window().set_position(PhysicalPosition::new(x, y));
            }
            mini.show().map(|()| mini)
        });
        MAKING.set(false);
        let mini = match mini {
            Ok(mini) => mini,
            Err(e) => {
                log::warn!("could not open the mini player: {e}");
                return;
            }
        };
        let action = |act: fn(&Rc<Self>)| {
            let weak = Rc::downgrade(self);
            move || {
                if let Some(app) = weak.upgrade() {
                    act(&app);
                }
            }
        };
        let with_value = |act: fn(&Rc<Self>, f32)| {
            let weak = Rc::downgrade(self);
            move |value| {
                if let Some(app) = weak.upgrade() {
                    act(&app, value);
                }
            }
        };
        mini.on_toggle_play(action(|app| app.toggle_play()));
        mini.on_next(action(|app| app.skip()));
        mini.on_previous(action(|app| app.previous()));
        mini.on_skip_by(with_value(|app, secs| app.skip_by(f64::from(secs))));
        // sync straight away for local seeks so quick wheel turns build on the new value
        mini.on_seek(with_value(|app, fraction| {
            app.seek_fraction(fraction);
            if !app.is_casting() {
                app.sync_mini();
            }
        }));
        let weak = Rc::downgrade(self);
        mini.on_set_volume(move |volume, committed| {
            if let Some(app) = weak.upgrade() {
                app.set_volume(volume, committed);
            }
        });
        mini.on_like(action(|app| {
            if let Some(id) = app.playing_id() {
                app.rate(id, Rating::Like, app.playing_rating());
            }
        }));
        mini.on_dismiss(action(|app| app.toggle_mini_player()));
        mini.on_expand(action(|app| {
            app.show_window();
            app.toggle_mini_player();
        }));
        // Alt+F4.
        let weak = Rc::downgrade(self);
        mini.window().on_close_requested(move || {
            if let Some(app) = weak.upgrade() {
                app.close_mini_player();
            }
            CloseRequestResponse::KeepWindowShown
        });
        // Saved once a move settles, as quitting may never come.
        let weak = Rc::downgrade(self);
        let weak_mini = mini.as_weak();
        let settle = slint::Timer::default();
        mini.window().on_winit_window_event(move |window, event| {
            match *event {
                WindowEvent::Moved(at) => {
                    let weak = weak.clone();
                    settle.start(
                        TimerMode::SingleShot,
                        Duration::from_millis(500),
                        move || {
                            if let Some(app) = weak.upgrade() {
                                app.save_mini_position(at.x, at.y);
                            }
                        },
                    );
                }
                // Show desktop (Win+D) minimises it too; bring it back unfocused,
                // a loop turn later so winit isn't re-entered mid-resize.
                WindowEvent::Resized(_)
                    if window.with_winit_window(|w| w.is_minimized()).flatten() == Some(true) =>
                {
                    let weak_mini = weak_mini.clone();
                    slint::Timer::single_shot(Duration::ZERO, move || {
                        let Some(mini) = weak_mini.upgrade() else { return };
                        #[cfg(windows)]
                        if let Some(hwnd) = crate::hwnd(&mini.window().window_handle()) {
                            // SAFETY: `hwnd` is the live mini player's, read just now on its thread.
                            unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
                        }
                        // Off Windows a minimised window is restored through
                        // winit itself, which unhides without taking the focus.
                        #[cfg(not(windows))]
                        mini.window()
                            .with_winit_window(|window| window.set_minimized(false));
                    });
                }
                _ => {}
            }
            EventResult::Propagate
        });
        let weak = mini.as_weak();
        mini.on_drag(move || {
            if let Some(mini) = weak.upgrade() {
                mini.window().with_winit_window(|window| {
                    let _ = window.drag_window();
                });
            }
        });
        *self.mini.borrow_mut() = Some(mini);
        self.ui().set_mini_open(true);
        self.theme_mini();
        self.sync_mini();
        // Kept in step by the tick, as the song's art lands later.
        self.wake_tick();
    }

    /// Dropped a tick later, as its own callback may be what closes it.
    pub(in crate::app) fn close_mini_player(&self) {
        let Some(mini) = self.mini.take() else {
            return;
        };
        let at = mini.window().position();
        self.save_mini_position(at.x, at.y);
        let _ = mini.hide();
        self.ui().set_mini_open(false);
        self.sync_tick_interval();
        slint::Timer::single_shot(Duration::ZERO, move || drop(mini));
    }

    /// Each save writes settings.json, and `Moved` also fires as it opens.
    /// Off-screen ones are skipped, as minimised windows sit at -32000.
    fn save_mini_position(&self, x: i32, y: i32) {
        let at = Some((x, y));
        if self.state.borrow().settings.mini_position != at && self.on_screen(x, y) {
            self.update_settings(|s| s.mini_position = at);
        }
    }

    /// Whether a monitor shows enough of the mini player at `x`, `y` to grab
    /// it, as one unplugged or shrunk since could hide it.
    fn on_screen(&self, x: i32, y: i32) -> bool {
        const GRAB: (i32, i32) = (160, 60);
        self.ui()
            .window()
            .with_winit_window(|window| {
                window.available_monitors().any(|monitor| {
                    let (at, size) = (monitor.position(), monitor.size());
                    let (right, bottom) = (at.x + size.width as i32, at.y + size.height as i32);
                    x >= at.x && y >= at.y && x + GRAB.0 <= right && y + GRAB.1 <= bottom
                })
            })
            .unwrap_or(false)
    }

    pub(in crate::app) fn theme_mini(&self) {
        if let Some(mini) = &*self.mini.borrow() {
            let ui = self.ui();
            let (from, to) = (ui.global::<Theme>(), mini.global::<Theme>());
            to.set_look(from.get_look());
            to.set_accent(from.get_accent());
        }
    }

    /// Syncs all mini player properties on track, playback state, rating, art, or open changes.
    pub(in crate::app) fn sync_mini(&self) {
        let mini = self.mini.borrow();
        let Some(mini) = mini.as_ref() else {
            return;
        };
        let ui = self.ui();
        let api = ui.global::<ApiGlobal>();
        mini.set_has_track(ui.get_has_track());
        mini.set_song(ui.get_np_title());
        mini.set_artists(ui.get_np_artists());
        mini.set_art(ui.get_np_art());
        mini.set_playing(api.get_is_playing());
        mini.set_volume(ui.get_volume());
        mini.set_muted(ui.get_muted());
        mini.set_rating(self.playing_rating().index());
        mini.set_can_rate(ui.get_can_rate());
        mini.set_loading(if self.is_casting() {
            ui.get_np_loading()
        } else {
            self.np_loading.get()
        });
        mini.set_podcast(ui.get_np_podcast());
        let duration = self.state.borrow().playback.duration;
        mini.set_progress(if duration > 0.0 {
            (self.position() / duration) as f32
        } else {
            0.0
        });
    }

    /// Updates only the mini player's progress bar on playback ticks.
    pub(in crate::app) fn sync_mini_progress(&self, position: f64, duration: f64) {
        if let Some(mini) = self.mini.borrow().as_ref() {
            mini.set_progress(if duration > 0.0 {
                (position / duration) as f32
            } else {
                0.0
            });
        }
    }

    /// Updates only the mini player's loading spinner when buffering state flips.
    pub(in crate::app) fn sync_mini_loading(&self, loading: bool) {
        if let Some(mini) = self.mini.borrow().as_ref() {
            mini.set_loading(loading);
        }
    }

    // updates only MiniPlayer's volume fields to avoid copying every property mid-drag
    pub(in crate::app) fn sync_mini_volume(&self, volume: f32, muted: bool) {
        if let Some(mini) = self.mini.borrow().as_ref() {
            mini.set_volume(volume);
            mini.set_muted(muted);
        }
    }
}
