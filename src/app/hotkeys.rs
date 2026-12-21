//! Global hotkeys as Settings records, shows and registers them.

use std::rc::Rc;

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use super::App;
use crate::{
    HotkeyRow, SettingsExtras,
    i18n::tr,
    platform::hotkeys::{self, Command, Hotkey, Hotkeys, Refusals, Refused},
};

impl App {
    /// Registers the saved hotkeys and lists them; run at start and once they change.
    pub(super) fn apply_hotkeys(&self) {
        let keys = self.state.borrow().settings.hotkeys;
        if let Some(refused) = self.register_hotkeys(&keys) {
            self.show_hotkeys(&keys, refused);
        }
    }

    /// `None` without the tray's window, which leaves Settings' rows hidden.
    fn register_hotkeys(&self, keys: &Hotkeys) -> Option<Refusals> {
        Some(hotkeys::register(self.tray.get()?.hwnd(), keys))
    }

    fn show_hotkeys(&self, keys: &Hotkeys, refused: Refusals) {
        let rows: Vec<HotkeyRow> = (Command::ALL.into_iter().zip(keys).zip(refused))
            .map(|((command, key), refused)| HotkeyRow {
                name: command.name().into(),
                keys: if key.is_set() {
                    key.label().into()
                } else {
                    SharedString::new()
                },
                on: key.on,
                note: refused.map_or_else(SharedString::new, |why| refusal(*key, why)),
            })
            .collect();
        self.ui()
            .global::<SettingsExtras>()
            .set_hotkeys(ModelRc::new(VecModel::from(rows)));
    }

    /// Says why a row's keys weren't taken, until the rows next change.
    fn hotkey_note(&self, index: usize, note: SharedString) {
        let rows = self.ui().global::<SettingsExtras>().get_hotkeys();
        if let Some(mut row) = rows.row_data(index) {
            row.note = note;
            rows.set_row_data(index, row);
        }
    }

    /// Drops a running capture; the caller registers the hotkeys again.
    fn end_capture(&self) {
        let ui = self.ui();
        let prefs = ui.global::<SettingsExtras>();
        if prefs.get_hotkey_capturing() >= 0 {
            if let Some(window) = self.main_hwnd() {
                hotkeys::stop_capture(window);
            }
            prefs.set_hotkey_capturing(-1);
        }
    }

    /// Starts recording keys for the row at `index`, or with -1 stops.
    pub(super) fn capture_hotkey(self: &Rc<Self>, index: i32) {
        self.end_capture();
        let Some(command) = Command::at(index) else {
            return self.apply_hotkeys();
        };
        let (Some(window), Some(tray)) = (self.main_hwnd(), self.tray.get()) else {
            return self.apply_hotkeys();
        };
        // Lily's own would fire instead of reaching the window.
        hotkeys::unregister(tray.hwnd());
        self.ui()
            .global::<SettingsExtras>()
            .set_hotkey_capturing(index);
        // Windows captures through the tray window's own messages; elsewhere
        // the window's key scope must hold focus to hear the key.
        #[cfg(not(windows))]
        self.ui().invoke_focus_keys();
        let weak = Rc::downgrade(self);
        hotkeys::capture(window, move |key| {
            if let Some(app) = weak.upgrade() {
                app.hotkey_captured(command, key);
            }
        });
    }

    fn hotkey_captured(&self, command: Command, key: Option<Hotkey>) {
        self.ui()
            .global::<SettingsExtras>()
            .set_hotkey_capturing(-1);
        let Some(key) = key else {
            self.apply_hotkeys();
            return;
        };
        let mut keys = self.state.borrow().settings.hotkeys;
        let note: SharedString = if key.needs_modifier() {
            tr!("Add Ctrl, Alt, Shift or Win. Only F13 to F24 work alone.").into()
        } else if !key.valid() {
            refusal(key, Refused::NotAllowed)
        } else if let Some(other) = hotkeys::clash(&keys, command, key) {
            tr!("Already used for {}.", other.name()).into()
        } else {
            keys[command as usize] = key;
            return self.try_hotkeys(command, keys);
        };
        self.apply_hotkeys();
        self.hotkey_note(command as usize, note);
    }

    /// From a row's switch; turning on one without keys records them first.
    pub(super) fn set_hotkey_on(self: &Rc<Self>, index: i32, on: bool) {
        let Some(command) = Command::at(index) else {
            return;
        };
        self.end_capture();
        let mut keys = self.state.borrow().settings.hotkeys;
        let key = &mut keys[command as usize];
        if on && !key.is_set() {
            return self.capture_hotkey(index);
        }
        key.on = on;
        self.try_hotkeys(command, keys);
    }

    /// Saves `keys` if Windows lets `command` have its own, else keeps the old ones.
    fn try_hotkeys(&self, command: Command, keys: Hotkeys) {
        let Some(refused) = self.register_hotkeys(&keys) else {
            return;
        };
        if let Some(why) = refused[command as usize] {
            self.apply_hotkeys();
            self.hotkey_note(command as usize, refusal(keys[command as usize], why));
        } else {
            self.update_settings(|s| s.hotkeys = keys);
            self.show_hotkeys(&keys, refused);
        }
    }
}

fn refusal(key: Hotkey, why: Refused) -> SharedString {
    match why {
        Refused::Taken => tr!(
            "Windows refused {}, as another app already uses it.",
            key.label()
        ),
        Refused::NotAllowed => tr!("Windows doesn't allow {} as a shortcut.", key.label()),
    }
    .into()
}
