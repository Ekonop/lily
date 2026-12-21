//! System-wide shortcuts and the capture Settings records a new one with.
//!
//! A key is an X11 keysym, which is what the UI's `Key` names come from and
//! what the shortcuts dialog shows. Holding a key of the app's own is the
//! desktop's call: on Wayland (and on X11 desktops that run one) that is the
//! `org.freedesktop.portal.GlobalShortcuts` portal, which `portal.rs` drives.
//! Where no portal answers, registration is refused and Settings says so;
//! media keys and MPRIS still control playback either way. Capture always
//! works, from the window's own key events.

use std::{cell::RefCell, time::Duration};

use serde::{Deserialize, Serialize};

use crate::i18n::tr;

#[path = "portal_shortcuts_linux.rs"]
mod portal;

/// A stand-in for the window a hotkey is registered on. X11 grabs are held by
/// the connection rather than a window, so nothing is passed on to the grab.
pub type HWND = *mut std::ffi::c_void;

/// In Settings' order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Command {
    PlayPause,
    Next,
    Previous,
    VolumeUp,
    VolumeDown,
    ShowHide,
}

impl Command {
    pub const ALL: [Self; 6] = [
        Self::PlayPause,
        Self::Next,
        Self::Previous,
        Self::VolumeUp,
        Self::VolumeDown,
        Self::ShowHide,
    ];

    /// A Settings row's.
    pub fn at(index: impl TryInto<usize>) -> Option<Self> {
        Self::ALL.get(index.try_into().ok()?).copied()
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::PlayPause => tr!("Play or pause"),
            Self::Next => tr!("Next"),
            Self::Previous => tr!("Previous"),
            Self::VolumeUp => tr!("Volume up"),
            Self::VolumeDown => tr!("Volume down"),
            Self::ShowHide => tr!("Show or hide Lily"),
        }
    }
}

/// Each command's keys, by `Command::ALL`'s order.
pub type Hotkeys = [Hotkey; Command::ALL.len()];

/// An X11 keysym with modifier flags; key 0 is unbound. The flags keep
/// Windows' layout so a saved shortcut reads the same either way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hotkey {
    pub key: u16,
    pub modifiers: u8,
    pub on: bool,
}

/// Alt, Ctrl, Shift and Super, in Windows' `MOD_*` bits.
const MOD_ALT: u8 = 0x1;
const MOD_CONTROL: u8 = 0x2;
const MOD_SHIFT: u8 = 0x4;
const MOD_WIN: u8 = 0x8;
const MODIFIERS: u8 = MOD_ALT | MOD_CONTROL | MOD_SHIFT | MOD_WIN;

/// Keysyms for the modifiers themselves, which a shortcut is not.
const XK_SHIFT_L: u16 = 0xffe1;
const XK_SHIFT_R: u16 = 0xffe2;
const XK_CONTROL_L: u16 = 0xffe3;
const XK_CONTROL_R: u16 = 0xffe4;
const XK_META_L: u16 = 0xffe7;
const XK_META_R: u16 = 0xffe8;
const XK_ALT_L: u16 = 0xffe9;
const XK_ALT_R: u16 = 0xffea;
const XK_SUPER_L: u16 = 0xffeb;
const XK_SUPER_R: u16 = 0xffec;
const XK_HYPER_L: u16 = 0xffed;
const XK_HYPER_R: u16 = 0xffee;

const XK_F1: u16 = 0xffbe;
const XK_F12: u16 = 0xffc9;
const XK_F13: u16 = 0xffca;
const XK_F24: u16 = 0xffd5;
const XK_ESCAPE: u16 = 0xff1b;

fn is_modifier(key: u16) -> bool {
    matches!(
        key,
        XK_SHIFT_L
            | XK_SHIFT_R
            | XK_CONTROL_L
            | XK_CONTROL_R
            | XK_META_L
            | XK_META_R
            | XK_ALT_L
            | XK_ALT_R
            | XK_SUPER_L
            | XK_SUPER_R
            | XK_HYPER_L
            | XK_HYPER_R
    )
}

impl Hotkey {
    pub fn is_set(self) -> bool {
        self.key != 0
    }

    /// A bare key would steal its everyday use, bar F13-F24, which no keyboard types with.
    pub fn needs_modifier(self) -> bool {
        self.modifiers == 0 && !(XK_F13..=XK_F24).contains(&self.key)
    }

    /// Whether it can be registered, as a hand edit may say anything.
    /// F12 is kept for debuggers, as on Windows.
    pub fn valid(self) -> bool {
        self.is_set()
            && !is_modifier(self.key)
            && self.key != XK_F12
            && self.modifiers & !MODIFIERS == 0
            && !self.needs_modifier()
    }

    fn same_keys(self, other: Self) -> bool {
        (self.key, self.modifiers) == (other.key, other.modifiers)
    }

    /// As the keys are named, e.g. "Ctrl+Alt+P".
    pub fn label(self) -> String {
        label(self.key, self.modifiers, key_name)
    }
}

/// The other command already holding `key`'s combination.
pub fn clash(keys: &Hotkeys, command: Command, key: Hotkey) -> Option<Command> {
    Command::ALL
        .into_iter()
        .zip(keys)
        .find(|&(other, held)| other != command && held.is_set() && held.same_keys(key))
        .map(|(other, _)| other)
}

fn label(key: u16, modifiers: u8, name: impl Fn(u16) -> String) -> String {
    let mut out = String::new();
    for (flag, text) in [
        (MOD_CONTROL, "Ctrl"),
        (MOD_ALT, "Alt"),
        (MOD_SHIFT, "Shift"),
        (MOD_WIN, "Super"),
    ] {
        if modifiers & flag != 0 {
            out += text;
            out.push('+');
        }
    }
    out + &name(key)
}

/// The name a keysym is written with. Printable ASCII names itself, and the
/// named keys follow X11's own names, as the shortcuts dialog shows them.
fn key_name(key: u16) -> String {
    match key {
        0x20 => "Space".into(),
        0x21..=0x7e => (key as u8 as char).to_ascii_uppercase().to_string(),
        0x09 => "Tab".into(),
        0x08 => "Backspace".into(),
        0xff08 => "Backspace".into(),
        0xff09 => "Tab".into(),
        0xff0d => "Enter".into(),
        0xff1b => "Esc".into(),
        0xff50 => "Home".into(),
        0xff51 => "Left".into(),
        0xff52 => "Up".into(),
        0xff53 => "Right".into(),
        0xff54 => "Down".into(),
        0xff55 => "Page Up".into(),
        0xff56 => "Page Down".into(),
        0xff57 => "End".into(),
        0xff63 => "Insert".into(),
        0xffff => "Delete".into(),
        0xff8d => "Num Enter".into(),
        0xff95 => "Num Home".into(),
        0xff96 => "Num Left".into(),
        0xff97 => "Num Up".into(),
        0xff98 => "Num Right".into(),
        0xff99 => "Num Down".into(),
        0xff9a => "Num Page Up".into(),
        0xff9b => "Num Page Down".into(),
        0xff9c => "Num End".into(),
        0xff9e => "Num Insert".into(),
        0xff9f => "Num Delete".into(),
        0xffbd => "Num =".into(),
        0xffaa => "Num *".into(),
        0xffab => "Num +".into(),
        0xffac => "Num ,".into(),
        0xffad => "Num -".into(),
        0xffae => "Num .".into(),
        0xffaf => "Num /".into(),
        0xfe03 => "AltGr".into(),
        0xffe5 => "Caps Lock".into(),
        0xff7f => "Num Lock".into(),
        0xff14 => "Scroll Lock".into(),
        0xff13 => "Pause".into(),
        0xff61 => "Print".into(),
        0xff67 => "Menu".into(),
        k if (XK_F1..=XK_F24).contains(&k) => format!("F{}", k - XK_F1 + 1),
        _ => tr!("Key {}", key),
    }
}

/// Why a hotkey was turned down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// Another app holds it. Only Windows can tell: the portal just refuses.
    #[allow(dead_code)]
    Taken,
    /// Reserved, or this desktop gives no way to hold it at all.
    NotAllowed,
}

/// Each command's refusal, by `Command::ALL`'s order.
pub type Refusals = [Option<Refused>; Command::ALL.len()];

/// Registers each set and on shortcut through the desktop's shortcut portal.
///
/// A key the desktop does not take comes back refused, and Settings says so;
/// media keys and MPRIS still control playback.
pub fn register(_hwnd: HWND, keys: &Hotkeys) -> Refusals {
    let mut refused = [None; Command::ALL.len()];
    let mut wanted: Vec<(String, String, String)> = Vec::new();
    let mut slots: Vec<usize> = Vec::new();
    for (id, (command, key)) in Command::ALL.into_iter().zip(keys).enumerate() {
        if key.on && key.valid() {
            wanted.push((portal::id_for(command), command.name().to_owned(), trigger(*key)));
            slots.push(id);
        }
    }
    if wanted.is_empty() {
        portal::clear();
        return refused;
    }
    if !portal::available() {
        for id in slots {
            refused[id] = Some(Refused::NotAllowed);
        }
        log::info!(
            "global hotkeys need the desktop's GlobalShortcuts portal, which this desktop does not offer; media keys and MPRIS still work"
        );
        return refused;
    }
    let bound = portal::bind(&wanted);
    for (id, (bound_id, _, _)) in slots.into_iter().zip(&wanted) {
        if !bound.iter().any(|taken| taken == bound_id) {
            refused[id] = Some(Refused::NotAllowed);
        }
    }
    refused
}

pub fn unregister(_hwnd: HWND) {
    portal::clear();
}

/// A shortcut as the portal writes one: `CTRL+ALT+p`, with the modifiers in
/// the desktop entry spec's names and the key as GLib names it.
fn trigger(key: Hotkey) -> String {
    let mut out = String::new();
    for (flag, name) in [
        (MOD_CONTROL, "CTRL"),
        (MOD_ALT, "ALT"),
        (MOD_SHIFT, "SHIFT"),
        (MOD_WIN, "LOGO"),
    ] {
        if key.modifiers & flag != 0 {
            out += name;
            out.push('+');
        }
    }
    out + &trigger_key(key.key)
}

/// The XDG/GDK name of a keysym, which is not quite the label the UI shows:
/// the modifiers of page up are spelled with an underscore and printable
/// keys are the character itself.
fn trigger_key(key: u16) -> String {
    match key {
        0x20 => "space".into(),
        // GDK takes letters as typed: lowercase for a plain key, and the
        // desktop matches the layout's own key.
        k if (0x21..=0x7e).contains(&k) => (k as u8 as char).to_ascii_lowercase().to_string(),
        0xff08 => "BackSpace".into(),
        0xff09 => "Tab".into(),
        0xff0d => "Return".into(),
        0xff1b => "Escape".into(),
        0xff50 => "Home".into(),
        0xff51 => "Left".into(),
        0xff52 => "Up".into(),
        0xff53 => "Right".into(),
        0xff54 => "Down".into(),
        0xff55 => "Page_Up".into(),
        0xff56 => "Page_Down".into(),
        0xff57 => "End".into(),
        0xff63 => "Insert".into(),
        0xffff => "Delete".into(),
        0xff61 => "Print".into(),
        k if (XK_F1..=XK_F24).contains(&k) => format!("F{}", k - XK_F1 + 1),
        // Anything else falls back to the keysym's own name.
        k => key_name(k),
    }
}

type Captured = Box<dyn FnOnce(Option<Hotkey>)>;

thread_local! {
    static CAPTURE: RefCell<Option<Captured>> = const { RefCell::new(None) };
}

/// Hands `done` the next combination pressed in `window`, or `None` for Esc
/// or the window losing focus; replaces any capture already running.
///
/// The keys come from the window's own key events, so the UI sends them here
/// while `hotkey_capturing` is on.
pub fn capture(_window: HWND, done: impl FnOnce(Option<Hotkey>) + 'static) {
    CAPTURE.set(Some(Box::new(done)));
}

/// Ends a capture without calling it back.
pub fn stop_capture(_window: HWND) {
    CAPTURE.take();
}

/// A key press from the window while a capture is running: `key` is the
/// keysym, `modifiers` the same `MOD_*` bits as a `Hotkey`'s.
///
/// Returns whether the key was taken by the capture, so the UI can swallow it
/// instead of letting it act on the page.
pub fn feed_key(key: u16, modifiers: u8) -> bool {
    let capturing = CAPTURE.with_borrow(|c| c.is_some());
    if !capturing {
        return false;
    }
    if is_modifier(key) {
        // A modifier on its own is not a shortcut; the event carries the
        // modifiers of the key it accompanies.
        return true;
    }
    let cancel = key == XK_ESCAPE && modifiers == 0;
    let key = (!cancel).then_some(Hotkey {
        key,
        modifiers,
        on: true,
    });
    finish(key);
    true
}

fn finish(key: Option<Hotkey>) {
    let done = CAPTURE.take();
    // After this event, so the app's state is never borrowed inside a key handler.
    if let Some(done) = done {
        slint::Timer::single_shot(Duration::ZERO, move || done(key));
    }
}

/// The `MOD_*` bits for the four modifier flags a UI key event carries.
pub fn modifiers_from(control: bool, alt: bool, shift: bool, win: bool) -> u8 {
    let mut modifiers = 0;
    for (held, flag) in [
        (control, MOD_CONTROL),
        (alt, MOD_ALT),
        (shift, MOD_SHIFT),
        (win, MOD_WIN),
    ] {
        if held {
            modifiers |= flag;
        }
    }
    modifiers
}

/// The keysym a UI key name stands for, as the UI reports arrows and letters
/// by name. `None` when the character names no keysym Lily maps.
pub fn keysym(name: &str) -> Option<u16> {
    let mut chars = name.chars();
    let first = chars.next()?;
    if chars.next().is_none() && first.is_ascii_graphic() {
        return Some(first.to_ascii_lowercase() as u16);
    }
    Some(match name {
        " " | "Space" => 0x20,
        "Tab" => 0xff09,
        "Backspace" => 0xff08,
        "Return" => 0xff0d,
        "Escape" => 0xff1b,
        "Home" => 0xff50,
        "LeftArrow" => 0xff51,
        "UpArrow" => 0xff52,
        "RightArrow" => 0xff53,
        "DownArrow" => 0xff54,
        "PageUp" => 0xff55,
        "PageDown" => 0xff56,
        "End" => 0xff57,
        "Insert" => 0xff63,
        "Delete" => 0xffff,
        "F1" => 0xffbe,
        "F2" => 0xffbf,
        "F3" => 0xffc0,
        "F4" => 0xffc1,
        "F5" => 0xffc2,
        "F6" => 0xffc3,
        "F7" => 0xffc4,
        "F8" => 0xffc5,
        "F9" => 0xffc6,
        "F10" => 0xffc7,
        "F11" => 0xffc8,
        "F12" => 0xffc9,
        "F13" => 0xffca,
        "F14" => 0xffcb,
        "F15" => 0xffcc,
        "F16" => 0xffcd,
        "F17" => 0xffce,
        "F18" => 0xffcf,
        "F19" => 0xffd0,
        "F20" => 0xffd1,
        "F21" => 0xffd2,
        "F22" => 0xffd3,
        "F23" => 0xffd4,
        "F24" => 0xffd5,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_name_modifiers_and_keys() {
        let ctrl_alt_p = Hotkey {
            key: b'p' as u16,
            modifiers: MOD_CONTROL | MOD_ALT,
            on: true,
        };
        assert_eq!(ctrl_alt_p.label(), "Ctrl+Alt+P");
        let f13 = Hotkey {
            key: 0xffca,
            modifiers: 0,
            on: true,
        };
        assert_eq!(f13.label(), "F13");
        assert!(!f13.needs_modifier());
        assert!(f13.valid());
    }

    #[test]
    fn plain_keys_are_refused_and_clashes_found() {
        let bare = Hotkey {
            key: b'k' as u16,
            modifiers: 0,
            on: true,
        };
        assert!(bare.needs_modifier());
        assert!(!bare.valid());
        let taken = Hotkey {
            key: b'k' as u16,
            modifiers: MOD_CONTROL,
            on: true,
        };
        let mut keys = [Hotkey::default(); Command::ALL.len()];
        keys[Command::Next as usize] = taken;
        assert_eq!(clash(&keys, Command::Previous, taken), Some(Command::Next));
    }

    #[test]
    fn ui_keys_become_keysyms() {
        assert_eq!(keysym("A"), Some(0x61));
        assert_eq!(keysym("F5"), Some(0xffc2));
        assert_eq!(keysym("LeftArrow"), Some(0xff51));
        assert_eq!(keysym("nope"), None);
    }
}
