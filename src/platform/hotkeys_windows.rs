//! System-wide shortcuts, held by the tray's hidden window, and the capture
//! Settings records a new one with.

use std::{cell::RefCell, time::Duration};

use serde::{Deserialize, Serialize};
use windows_sys::Win32::{
    Foundation::{ERROR_HOTKEY_ALREADY_REGISTERED, HWND, LPARAM, LRESULT, WPARAM},
    UI::{
        Input::KeyboardAndMouse::{
            GetKeyNameTextW, GetKeyState, MAPVK_VK_TO_VSC_EX, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
            MOD_SHIFT, MOD_WIN, MapVirtualKeyW, RegisterHotKey, UnregisterHotKey, VK_CONTROL,
            VK_DELETE, VK_DIVIDE, VK_DOWN, VK_ESCAPE, VK_F1, VK_F12, VK_F13, VK_F24, VK_INSERT,
            VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU, VK_NUMLOCK, VK_PACKET, VK_PAUSE,
            VK_PRIOR, VK_PROCESSKEY, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT,
        },
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{
            MSG, PM_REMOVE, PeekMessageW, WM_CHAR, WM_DEADCHAR, WM_KEYDOWN, WM_KILLFOCUS,
            WM_SYSCHAR, WM_SYSDEADCHAR, WM_SYSKEYDOWN,
        },
    },
};

use crate::i18n::tr;

/// In Settings' order; the index is Windows' hotkey id.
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

    /// A Settings row's, or a hotkey id's.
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

/// A virtual key with `MOD_*` flags; key 0 is unbound.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hotkey {
    pub key: u16,
    pub modifiers: u8,
    pub on: bool,
}

const MODIFIERS: u8 = (MOD_ALT | MOD_CONTROL | MOD_SHIFT | MOD_WIN) as u8;
/// The modifiers with a key of their own, in the order they're written; Win has two.
const NAMED: [(u32, u16); 3] = [
    (MOD_CONTROL, VK_CONTROL),
    (MOD_ALT, VK_MENU),
    (MOD_SHIFT, VK_SHIFT),
];

fn is_modifier(key: u16) -> bool {
    matches!(
        key,
        VK_SHIFT
            | VK_CONTROL
            | VK_MENU
            | VK_LSHIFT
            | VK_RSHIFT
            | VK_LCONTROL
            | VK_RCONTROL
            | VK_LMENU
            | VK_RMENU
            | VK_LWIN
            | VK_RWIN
    )
}

impl Hotkey {
    pub fn is_set(self) -> bool {
        self.key != 0
    }

    /// A bare key would steal its everyday use, bar F13-F24, which no keyboard types with.
    pub fn needs_modifier(self) -> bool {
        self.modifiers == 0 && !(VK_F13..=VK_F24).contains(&self.key)
    }

    /// Whether it can be registered, as a hand edit may say anything.
    /// F12 is kept for debuggers, so Windows says never to take it.
    pub fn valid(self) -> bool {
        self.is_set()
            && !is_modifier(self.key)
            && self.key != VK_F12
            && self.modifiers & !MODIFIERS == 0
            && !self.needs_modifier()
    }

    fn same_keys(self, other: Self) -> bool {
        (self.key, self.modifiers) == (other.key, other.modifiers)
    }

    /// As the keyboard layout names the keys, e.g. "Ctrl+Alt+P".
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
    for (flag, vk) in NAMED {
        if u32::from(modifiers) & flag != 0 {
            out += &name(vk);
            out.push('+');
        }
    }
    // The layout calls it "Left Windows", which reads oddly here.
    if u32::from(modifiers) & MOD_WIN != 0 {
        out += "Win+";
    }
    out + &name(key)
}

/// `GetKeyNameTextW`'s lparam for a scan code from `MAPVK_VK_TO_VSC_EX`.
fn key_lparam(key: u16, scan: u32) -> i32 {
    let (scan, extended) = match key {
        // Pause maps to E1 1D and Num Lock to plain 45, which Windows names the other way about.
        VK_PAUSE => (0x45, false),
        VK_NUMLOCK => (0x45, true),
        // Some builds drop the E0 prefix for the arrows and their block.
        _ => (
            scan & 0xFF,
            scan & 0xFF00 != 0
                || (VK_PRIOR..=VK_DOWN).contains(&key)
                || matches!(key, VK_INSERT | VK_DELETE | VK_DIVIDE),
        ),
    };
    ((scan << 16) | (u32::from(extended) << 24)) as i32
}

fn key_name(key: u16) -> String {
    // SAFETY: plain values in and out.
    let scan = unsafe { MapVirtualKeyW(key.into(), MAPVK_VK_TO_VSC_EX) };
    let mut text = [0u16; 64];
    let len = if scan == 0 {
        0
    } else {
        // SAFETY: `text` is writable for the length given.
        unsafe { GetKeyNameTextW(key_lparam(key, scan), text.as_mut_ptr(), text.len() as i32) }
    };
    match usize::try_from(len) {
        Ok(len) if len > 0 => String::from_utf16_lossy(&text[..len]),
        // F13-F24 often have no scan code, and media keys no name.
        _ if (VK_F1..=VK_F24).contains(&key) => format!("F{}", key - VK_F1 + 1),
        _ => tr!("Key {}", key),
    }
}

/// Why Windows turned a hotkey down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// Another app holds it.
    Taken,
    /// Reserved or otherwise not allowed.
    NotAllowed,
}

/// Each command's refusal, by `Command::ALL`'s order.
pub type Refusals = [Option<Refused>; Command::ALL.len()];

/// Lets go of all of them, then registers each set and on.
pub fn register(hwnd: HWND, keys: &Hotkeys) -> Refusals {
    unregister(hwnd);
    let mut refused = [None; Command::ALL.len()];
    for (id, (command, key)) in Command::ALL.into_iter().zip(keys).enumerate() {
        if key.on && key.valid() {
            // Volume steps on while held; the rest act once a press.
            let repeat = match command {
                Command::VolumeUp | Command::VolumeDown => 0,
                _ => MOD_NOREPEAT,
            };
            // SAFETY: `hwnd` is the tray's live window on this thread.
            let ok = unsafe {
                RegisterHotKey(
                    hwnd,
                    id as i32,
                    u32::from(key.modifiers) | repeat,
                    key.key.into(),
                )
            } != 0;
            if !ok {
                let taken = std::io::Error::last_os_error().raw_os_error()
                    == Some(ERROR_HOTKEY_ALREADY_REGISTERED as i32);
                refused[id] = Some(if taken {
                    Refused::Taken
                } else {
                    Refused::NotAllowed
                });
            }
        }
    }
    refused
}

pub fn unregister(hwnd: HWND) {
    for id in 0..Command::ALL.len() {
        // SAFETY: `hwnd` is the tray's window; an id never registered just fails.
        unsafe { UnregisterHotKey(hwnd, id as i32) };
    }
}

type Captured = Box<dyn FnOnce(Option<Hotkey>)>;

thread_local! {
    static CAPTURE: RefCell<Option<Captured>> = const { RefCell::new(None) };
}

const CAPTURE_ID: usize = 1;

/// Hands `done` the next combination pressed in `window`, or `None` for Esc
/// or the window losing focus; replaces any capture already running.
pub fn capture(window: HWND, done: impl FnOnce(Option<Hotkey>) + 'static) {
    stop_capture(window);
    CAPTURE.set(Some(Box::new(done)));
    // SAFETY: `window` is the app's live window on this thread, which owns the subclass.
    if unsafe { SetWindowSubclass(window, Some(capture_proc), CAPTURE_ID, 0) } == 0 {
        finish(window, None);
    }
}

/// Ends a capture without calling it back.
pub fn stop_capture(window: HWND) {
    CAPTURE.take();
    // SAFETY: as in `capture`; removing one not set just fails.
    unsafe { RemoveWindowSubclass(window, Some(capture_proc), CAPTURE_ID) };
}

fn held(key: u16) -> bool {
    // SAFETY: plain value in and out.
    unsafe { GetKeyState(key.into()) < 0 }
}

fn finish(window: HWND, key: Option<Hotkey>) {
    let done = CAPTURE.take();
    stop_capture(window);
    // The key's char is already queued and would otherwise beep or type.
    let mut msg = MSG::default();
    for (first, last) in [(WM_CHAR, WM_DEADCHAR), (WM_SYSCHAR, WM_SYSDEADCHAR)] {
        // SAFETY: `msg` is writable and `window` is on this thread.
        while unsafe { PeekMessageW(&mut msg, window, first, last, PM_REMOVE) } != 0 {}
    }
    // After this message, so the app's state is never borrowed inside a window proc.
    if let Some(done) = done {
        slint::Timer::single_shot(Duration::ZERO, move || done(key));
    }
}

unsafe extern "system" fn capture_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    match msg {
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let key = wparam as u16;
            // Modifiers pass, so the window keeps track of them.
            if !is_modifier(key) && !matches!(key, VK_PROCESSKEY | VK_PACKET) {
                let mut modifiers = 0;
                for (flag, vk) in NAMED {
                    if held(vk) {
                        modifiers |= flag as u8;
                    }
                }
                if held(VK_LWIN) || held(VK_RWIN) {
                    modifiers |= MOD_WIN as u8;
                }
                let cancel = key == VK_ESCAPE && modifiers == 0;
                finish(
                    hwnd,
                    (!cancel).then_some(Hotkey {
                        key,
                        modifiers,
                        on: true,
                    }),
                );
                return 0;
            }
        }
        WM_KILLFOCUS => finish(hwnd, None),
        _ => {}
    }
    // SAFETY: the arguments are the ones Windows passed in.
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_LEFT, VK_NUMPAD4};

    use super::*;

    fn key(key: u16, modifiers: u32) -> Hotkey {
        Hotkey {
            key,
            modifiers: modifiers as u8,
            on: true,
        }
    }

    #[test]
    fn checks_combinations() {
        let p = u16::from(b'P');
        assert!(key(p, MOD_CONTROL | MOD_ALT).valid());
        assert!(key(p, 0).needs_modifier());
        assert!(!key(p, 0).valid());
        assert!(key(VK_F13, 0).valid());
        assert!(key(VK_F24, 0).valid());
        assert!(!key(VK_F12, 0).valid());
        assert!(!key(VK_F12, MOD_CONTROL).valid());
        assert!(!key(VK_SHIFT, MOD_CONTROL).valid());
        assert!(!key(0, MOD_CONTROL).valid());
        assert!(!key(p, MOD_NOREPEAT).valid());
    }

    #[test]
    fn finds_clashes_with_other_commands_only() {
        let mut keys = Hotkeys::default();
        let combo = key(u16::from(b'P'), MOD_CONTROL);
        keys[0] = combo;
        assert_eq!(clash(&keys, Command::Next, combo), Some(Command::PlayPause));
        assert_eq!(clash(&keys, Command::PlayPause, combo), None);
        let off = Hotkey { on: false, ..combo };
        assert_eq!(clash(&keys, Command::Next, off), Some(Command::PlayPause));
        let other = key(u16::from(b'P'), MOD_CONTROL | MOD_SHIFT);
        assert_eq!(clash(&keys, Command::Next, other), None);
    }

    #[test]
    fn labels_in_order() {
        let name = |vk: u16| match vk {
            VK_CONTROL => "Ctrl".to_owned(),
            VK_MENU => "Alt".to_owned(),
            VK_SHIFT => "Shift".to_owned(),
            _ => char::from(vk as u8).to_string(),
        };
        let all = MOD_WIN | MOD_SHIFT | MOD_ALT | MOD_CONTROL;
        assert_eq!(
            label(u16::from(b'P'), all as u8, name),
            "Ctrl+Alt+Shift+Win+P"
        );
        assert_eq!(label(u16::from(b'K'), MOD_ALT as u8, name), "Alt+K");
        assert_eq!(label(u16::from(b'K'), 0, name), "K");
    }

    #[test]
    fn marks_extended_keys() {
        // Left and numpad 4 share scan code 0x4B; only the E0 bit tells them apart.
        assert_eq!(key_lparam(VK_LEFT, 0x4B), 0x014B_0000);
        assert_eq!(key_lparam(VK_LEFT, 0xE04B), 0x014B_0000);
        assert_eq!(key_lparam(VK_NUMPAD4, 0x4B), 0x004B_0000);
        assert_eq!(key_lparam(u16::from(b'P'), 0x19), 0x0019_0000);
        assert_eq!(key_lparam(VK_PAUSE, 0xE11D), 0x0045_0000);
        assert_eq!(key_lparam(VK_NUMLOCK, 0x45), 0x0145_0000);
    }

    #[test]
    fn names_function_keys() {
        assert!(key_name(VK_F13).contains("13"));
    }
}
