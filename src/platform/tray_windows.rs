//! The tray icon, and the hidden window that hears its clicks and a second
//! launch, with any arguments it hands over.

use std::{
    cell::{Cell, RefCell},
    ptr::{null, null_mut},
    rc::Rc,
    time::Duration,
};

use windows_sys::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
        System::{
            LibraryLoader::GetModuleHandleW,
            Power::{
                HPOWERNOTIFY, POWERBROADCAST_SETTING, RegisterPowerSettingNotification,
                UnregisterPowerSettingNotification,
            },
        },
        UI::{
            Shell::{
                NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
                NOTIFY_ICON_MESSAGE, NOTIFYICONDATAW, Shell_NotifyIconW,
            },
            WindowsAndMessaging::{
                AppendMenuW, CreatePopupMenu, CreateWindowExW, DEVICE_NOTIFY_WINDOW_HANDLE,
                DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow, GetCursorPos,
                GetSystemMetrics, HICON, IMAGE_ICON, LR_DEFAULTCOLOR, LoadImageW, MF_GRAYED,
                MF_SEPARATOR, MF_STRING, PBT_POWERSETTINGCHANGE, PostMessageW, RegisterClassW,
                RegisterWindowMessageW, SM_CXSMICON, SetForegroundWindow, TPM_NONOTIFY,
                TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, WM_APP, WM_CLOSE, WM_COPYDATA,
                WM_ENDSESSION, WM_HOTKEY, WM_LBUTTONUP, WM_NULL, WM_POWERBROADCAST, WM_RBUTTONUP,
                WM_SETTINGCHANGE, WNDCLASSW, WS_OVERLAPPED,
            },
        },
    },
    core::GUID,
};

use super::{hotkeys::Command, single_instance};
use crate::i18n::tr;

/// Windows' Battery Saver status GUID.
const GUID_POWER_SAVING_STATUS: GUID = GUID::from_u128(0xe00958c0_c213_4ace_ac77_fecced2eeea5);

fn same_guid(a: &GUID, b: &GUID) -> bool {
    (a.data1, a.data2, a.data3, a.data4) == (b.data1, b.data2, b.data3, b.data4)
}

/// By which a second launch finds this copy.
pub const CLASS: &str = "LilyTray";
/// A second launch asking for the main window.
pub const WM_SHOW: u32 = WM_APP + 1;
const WM_ICON: u32 = WM_APP + 2;

#[derive(Clone)]
pub enum Action {
    Toggle,
    Show,
    /// What a second launch asked for.
    Launch(crate::launch::Command),
    MiniPlayer,
    PlayPause,
    Next,
    Previous,
    /// A global hotkey's step, true for up.
    Volume(bool),
    /// The show/hide hotkey, which brings a buried window up rather than hiding it.
    ShowHide,
    Quit,
    /// A Windows setting changed, light or dark mode among them.
    SettingChanged,
    /// Battery Saver turned on or off.
    PowerChanged,
    /// Windows is signing out or shutting down; run straight away, as the
    /// process can be killed once the window proc returns.
    EndSession,
}

/// Read as the menu opens.
#[derive(Default)]
pub struct MenuState {
    pub shown: bool,
    pub mini_open: bool,
    pub playing: bool,
    pub has_track: bool,
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

struct Handler {
    on_action: Box<dyn Fn(Action)>,
    menu_state: Box<dyn Fn() -> MenuState>,
    icon: HICON,
    /// Broadcast as Explorer restarts, forgetting the icon.
    taskbar_created: u32,
    added: Cell<bool>,
    tip: Cell<[u16; TIP_LEN]>,
}

/// `szTip`'s length, its NUL included.
const TIP_LEN: usize = 128;

/// `text` as a tooltip, cut with an ellipsis to fit beside the NUL, never mid-character.
pub(super) fn tip<const N: usize>(text: &str) -> [u16; N] {
    let mut tip = [0; N];
    let text = crate::presence::clamp_text_within(text, N - 1, 0).unwrap_or_default();
    for (to, from) in tip.iter_mut().zip(text.encode_utf16()) {
        *to = from;
    }
    tip
}

thread_local! {
    // Shared borrows only, as the menu's modal loop re-enters the window proc.
    static HANDLER: RefCell<Option<Rc<Handler>>> = const { RefCell::new(None) };
}

impl Handler {
    fn notify(&self, hwnd: HWND, message: NOTIFY_ICON_MESSAGE) {
        let data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_ICON,
            hIcon: self.icon,
            szTip: self.tip.get(),
            ..Default::default()
        };
        // SAFETY: `data` is initialised and outlives the call.
        unsafe { Shell_NotifyIconW(message, &data) };
    }

    /// Once the window procedure has returned, so never inside a modal loop
    /// that holds the app's state, as a file dialog's.
    fn defer(self: &Rc<Self>, action: Action) {
        let handler = Rc::clone(self);
        slint::Timer::single_shot(Duration::ZERO, move || (handler.on_action)(action));
    }

    fn menu(self: &Rc<Self>, hwnd: HWND) {
        let state = (self.menu_state)();
        let items = [
            Some((
                Action::Toggle,
                true,
                if state.shown {
                    tr!("Hide Lily")
                } else {
                    tr!("Show Lily")
                },
            )),
            Some((
                Action::MiniPlayer,
                true,
                if state.mini_open {
                    tr!("Close mini player")
                } else {
                    tr!("Mini player")
                },
            )),
            None,
            Some((
                Action::PlayPause,
                state.has_track,
                if state.playing {
                    tr!("Pause")
                } else {
                    tr!("Play")
                },
            )),
            Some((Action::Next, state.has_track, tr!("Next"))),
            Some((Action::Previous, state.has_track, tr!("Previous"))),
            None,
            Some((Action::Quit, true, tr!("Quit"))),
        ];
        // SAFETY: the menu is made, shown and destroyed here; each string
        // lives through the call taking it.
        let chosen = unsafe {
            let menu = CreatePopupMenu();
            for (id, item) in items.iter().enumerate() {
                match item {
                    Some((_, enabled, label)) => {
                        let flags = if *enabled {
                            MF_STRING
                        } else {
                            MF_STRING | MF_GRAYED
                        };
                        AppendMenuW(menu, flags, id + 1, wide(label).as_ptr());
                    }
                    None => {
                        AppendMenuW(menu, MF_SEPARATOR, 0, null());
                    }
                }
            }
            let mut at = POINT { x: 0, y: 0 };
            GetCursorPos(&mut at);
            // Without this, a click elsewhere leaves the menu open.
            SetForegroundWindow(hwnd);
            let flags = TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY;
            let chosen = TrackPopupMenu(menu, flags, at.x, at.y, 0, hwnd, null());
            PostMessageW(hwnd, WM_NULL, 0, 0);
            DestroyMenu(menu);
            chosen
        };
        let chosen = usize::try_from(chosen)
            .ok()
            .and_then(|id| items.get(id.checked_sub(1)?));
        if let Some(Some((action, ..))) = chosen {
            self.defer(action.clone());
        }
    }
}

extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let handler = HANDLER.with_borrow(Clone::clone);
    if let Some(handler) = handler {
        match msg {
            WM_SHOW => {
                handler.defer(Action::Show);
                return 0;
            }
            WM_COPYDATA => {
                // SAFETY: Windows passed this message's own lparam.
                if let Some(command) = unsafe { single_instance::handed_over(lparam) } {
                    handler.defer(command.map_or(Action::Show, Action::Launch));
                    // Taken, so the second launch needn't ask for the window too.
                    return 1;
                }
            }
            // As `taskkill` sends; destroying this window would leave the app out of reach.
            WM_CLOSE => {
                handler.defer(Action::Quit);
                return 0;
            }
            // Not deferred: Windows can end the process as soon as this returns.
            WM_ENDSESSION if wparam != 0 => {
                (handler.on_action)(Action::EndSession);
                return 0;
            }
            WM_ICON => {
                // Showing rather than toggling, as a double-click is two clicks.
                match lparam as u32 {
                    WM_LBUTTONUP => handler.defer(Action::Show),
                    WM_RBUTTONUP => handler.menu(hwnd),
                    _ => {}
                }
                return 0;
            }
            WM_HOTKEY => {
                let action = Command::at(wparam).map(|command| match command {
                    Command::PlayPause => Action::PlayPause,
                    Command::Next => Action::Next,
                    Command::Previous => Action::Previous,
                    Command::VolumeUp => Action::Volume(true),
                    Command::VolumeDown => Action::Volume(false),
                    Command::ShowHide => Action::ShowHide,
                });
                if let Some(action) = action {
                    handler.defer(action);
                }
                return 0;
            }
            // Broadcast to top-level windows, so this one hears it even hidden.
            WM_SETTINGCHANGE => handler.defer(Action::SettingChanged),
            WM_POWERBROADCAST if wparam == PBT_POWERSETTINGCHANGE as usize => {
                let setting = lparam as *const POWERBROADCAST_SETTING;
                if !setting.is_null() {
                    // SAFETY: Windows points `lparam` at a `POWERBROADCAST_SETTING`, whose
                    // GUID is read unaligned without a reference to the whole, maybe short, struct.
                    let guid =
                        unsafe { std::ptr::addr_of!((*setting).PowerSetting).read_unaligned() };
                    if same_guid(&guid, &GUID_POWER_SAVING_STATUS) {
                        handler.defer(Action::PowerChanged);
                    }
                }
                return 1;
            }
            // 0 if registering failed, which would match `menu`'s WM_NULL.
            _ if msg == handler.taskbar_created && msg != 0 && handler.added.get() => {
                handler.notify(hwnd, NIM_ADD);
            }
            _ => {}
        }
    }
    // SAFETY: the arguments are the ones Windows passed in.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

pub struct Tray {
    hwnd: HWND,
    power_notify: HPOWERNOTIFY,
}

impl Tray {
    /// The icon shows once `set_visible` asks.
    pub fn new(
        on_action: impl Fn(Action) + 'static,
        menu_state: impl Fn() -> MenuState + 'static,
    ) -> Option<Self> {
        let class = wide(CLASS);
        // SAFETY: a null name asks for this exe's own module.
        let instance = unsafe { GetModuleHandleW(null()) };
        let window_class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: class.as_ptr(),
            ..Default::default()
        };
        // SAFETY: `window_class` and the name it points to live through both
        // calls; the window is never shown.
        let hwnd = unsafe {
            RegisterClassW(&window_class);
            CreateWindowExW(
                0,
                class.as_ptr(),
                class.as_ptr(),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                instance,
                null(),
            )
        };
        if hwnd.is_null() {
            log::warn!("could not make the tray's window");
            return None;
        }
        // SAFETY: GetSystemMetrics takes no pointers; the name is resource 1,
        // the exe's icon, as MAKEINTRESOURCE passes it.
        let icon = unsafe {
            let size = GetSystemMetrics(SM_CXSMICON);
            LoadImageW(instance, 1 as _, IMAGE_ICON, size, size, LR_DEFAULTCOLOR)
        };
        // SAFETY: the string is NUL-terminated and lives through the call.
        let taskbar_created = unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) };
        // Before HANDLER is set, so Windows' initial broadcast is ignored.
        // SAFETY: `hwnd` is a live window on this thread and the GUID is static.
        let power_notify = unsafe {
            RegisterPowerSettingNotification(
                hwnd,
                &GUID_POWER_SAVING_STATUS,
                DEVICE_NOTIFY_WINDOW_HANDLE,
            )
        };
        HANDLER.set(Some(Rc::new(Handler {
            on_action: Box::new(on_action),
            menu_state: Box::new(menu_state),
            icon,
            taskbar_created,
            added: Cell::new(false),
            tip: Cell::new(tip("Lily")),
        })));
        Some(Self { hwnd, power_notify })
    }

    /// Where global hotkeys go, as it lives as long as the app.
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub fn set_visible(&self, visible: bool) {
        HANDLER.with_borrow(|handler| {
            if let Some(handler) = handler
                && handler.added.replace(visible) != visible
            {
                handler.notify(self.hwnd, if visible { NIM_ADD } else { NIM_DELETE });
            }
        });
    }

    /// Kept for the icon's next showing when it's hidden.
    pub fn set_tip(&self, text: &str) {
        HANDLER.with_borrow(|handler| {
            if let Some(handler) = handler {
                handler.tip.set(tip(text));
                if handler.added.get() {
                    handler.notify(self.hwnd, NIM_MODIFY);
                }
            }
        });
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        if self.power_notify != 0 {
            // SAFETY: `power_notify` came from `RegisterPowerSettingNotification` and is freed once.
            unsafe { UnregisterPowerSettingNotification(self.power_notify) };
        }
        // Can run during thread-local teardown, as the app outlives `main`.
        let Ok(handler) = HANDLER.try_with(RefCell::take) else {
            return;
        };
        if let Some(handler) = handler {
            if handler.added.get() {
                handler.notify(self.hwnd, NIM_DELETE);
            }
            // SAFETY: the icon was loaded in `new` and is destroyed once.
            unsafe { DestroyIcon(handler.icon) };
        }
        // SAFETY: the window was made in `new` on this thread.
        unsafe { DestroyWindow(self.hwnd) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tips_fit_beside_their_nul_without_splitting_a_pair() {
        let text = |tip: &[u16; TIP_LEN]| {
            let end = tip.iter().position(|&u| u == 0).unwrap();
            String::from_utf16(&tip[..end]).unwrap()
        };
        assert_eq!(text(&tip("Song - Artist")), "Song - Artist");
        // A pair would straddle the last unit, so it goes whole.
        let long = format!("{}{}", "a".repeat(TIP_LEN - 3), "😀".repeat(4));
        let cut = text(&tip(&long));
        assert!(cut.encode_utf16().count() < TIP_LEN);
        assert!(cut.ends_with('…'));
        assert_eq!(tip::<TIP_LEN>("").iter().filter(|&&u| u != 0).count(), 0);
    }
}
