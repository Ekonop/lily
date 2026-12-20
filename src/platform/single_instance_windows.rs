//! Keeps one copy of the app running; a second launch focuses the first,
//! handing it its arguments.

use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM},
    System::{DataExchange::COPYDATASTRUCT, Threading::CreateMutexW},
    UI::WindowsAndMessaging::{
        AllowSetForegroundWindow, FindWindowW, GetWindowThreadProcessId, PostMessageW,
        SMTO_ABORTIFHUNG, SW_RESTORE, SendMessageTimeoutW, SetForegroundWindow, ShowWindow,
        WM_COPYDATA,
    },
};

use super::tray::{self, wide};
use crate::launch::{Command, MAX_LEN};

/// Marks `WM_COPYDATA` as a launch's arguments: "Lily".
const ARGUMENTS: usize = 0x4C69_6C79;
/// Long enough for a busy copy, short enough that a hung one isn't waited on.
const HAND_OVER_WITHIN_MS: u32 = 2000;

/// Kept from before the app was named Lily, so an older copy and a newer one
/// never run together, which would share the data folder as it moves.
const MUTEX_NAME: &str = "Local\\ytm-native-single-instance";

/// Holds the mutex until dropped, so an update can start the new copy
/// before this process has fully exited.
pub struct Guard(HANDLE);

impl Drop for Guard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the handle came from CreateMutexW and is closed once.
            unsafe { CloseHandle(self.0) };
        }
    }
}

/// Returns `None` if another instance is running, after handing it
/// `arguments` (`launch::arguments`) and focusing it.
pub fn acquire(window_class: &str, arguments: &str) -> Option<Guard> {
    acquire_named(MUTEX_NAME, window_class, tray::CLASS, arguments)
}

fn acquire_named(
    mutex: &str,
    window_class: &str,
    tray_class: &str,
    arguments: &str,
) -> Option<Guard> {
    let name = wide(mutex);
    // SAFETY: `name` is a valid NUL-terminated UTF-16 string.
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    let exists =
        std::io::Error::last_os_error().raw_os_error() == Some(ERROR_ALREADY_EXISTS as i32);
    let guard = Guard(handle);
    if handle.is_null() || !exists {
        return Some(guard);
    }
    // Let go of the other copy's mutex at once, rather than at exit.
    drop(guard);
    // The other copy shows itself: Slint takes a window in the tray as hidden
    // and would not draw it if shown from here.
    let found = find_window(tray_class);
    if !found.is_null() {
        let mut pid = 0;
        // SAFETY: `found` came from FindWindowW and `pid` is a valid out
        // pointer. The foreground grant lets that process come to the front.
        unsafe {
            GetWindowThreadProcessId(found, &mut pid);
            AllowSetForegroundWindow(pid);
        }
        // A copy that took the arguments shows itself; otherwise WM_SHOW asks it to.
        if !hand_over(found, arguments) {
            // SAFETY: `found` came from FindWindowW; the message carries no pointers.
            unsafe { PostMessageW(found, tray::WM_SHOW, 0, 0) };
        }
        return None;
    }
    // A copy from before the tray.
    let hwnd = find_window(window_class);
    if !hwnd.is_null() {
        // SAFETY: `hwnd` was just returned by FindWindowW.
        unsafe {
            ShowWindow(hwnd, SW_RESTORE);
            SetForegroundWindow(hwnd);
        }
    }
    None
}

fn packed(arguments: &str) -> COPYDATASTRUCT {
    COPYDATASTRUCT {
        dwData: ARGUMENTS,
        cbData: arguments.len() as u32,
        lpData: arguments.as_ptr().cast_mut().cast(),
    }
}

/// Whether the copy at `tray` took the arguments.
fn hand_over(tray: HWND, arguments: &str) -> bool {
    if arguments.is_empty() || arguments.len() > MAX_LEN {
        return false;
    }
    let data = packed(arguments);
    let mut answer = 0;
    // SAFETY: `tray` came from FindWindowW; `data` and the bytes it points to
    // outlive the call, which Windows copies them out in, and the receiver
    // only reads them.
    let sent = unsafe {
        SendMessageTimeoutW(
            tray,
            WM_COPYDATA,
            0,
            (&raw const data) as isize,
            SMTO_ABORTIFHUNG,
            HAND_OVER_WITHIN_MS,
            &mut answer,
        )
    };
    sent != 0 && answer != 0
}

/// A second launch's arguments from `WM_COPYDATA`'s `lparam`: None when the
/// message isn't one, `Some(None)` when they ask nothing known.
///
/// # Safety
/// `lparam` must be a `WM_COPYDATA`'s, as Windows passed it.
pub unsafe fn handed_over(lparam: LPARAM) -> Option<Option<Command>> {
    // SAFETY: the caller's: null or a COPYDATASTRUCT live until the message returns.
    let data = unsafe { (lparam as *const COPYDATASTRUCT).as_ref() }?;
    if data.dwData != ARGUMENTS {
        return None;
    }
    let len = data.cbData as usize;
    if len > MAX_LEN || data.lpData.is_null() {
        return Some(None);
    }
    // SAFETY: Windows copied `cbData` bytes to `lpData` for this message;
    // they are parsed into owned strings before it returns.
    let bytes = unsafe { std::slice::from_raw_parts(data.lpData.cast::<u8>(), len) };
    Some(std::str::from_utf8(bytes).ok().and_then(Command::parse))
}

fn find_window(class: &str) -> HWND {
    let class = wide(class);
    // SAFETY: `class` is NUL-terminated; a null title matches any window.
    unsafe { FindWindowW(class.as_ptr(), std::ptr::null()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch::Link;

    #[test]
    fn a_second_instance_is_refused() {
        let mutex = format!("Local\\ytm-native-test-{}", std::process::id());
        let acquire = || acquire_named(&mutex, "no such window", "no such window", "--play");
        let first = acquire();
        assert!(first.is_some(), "the first instance runs");
        assert!(acquire().is_none(), "a second instance stops");
        drop(first);
        assert!(
            acquire().is_some(),
            "a new copy runs once the first lets go, as after an update"
        );
    }

    #[test]
    fn reads_only_the_arguments_handed_over() {
        let read = |data: &COPYDATASTRUCT| {
            // SAFETY: `data` lives through the call, as a WM_COPYDATA's would.
            unsafe { handed_over((&raw const *data) as LPARAM) }
        };
        let play = packed("--play\0dQw4w9WgXcQ");
        assert_eq!(
            read(&play),
            Some(Some(Command::Play(Some(Link::Song(
                "dQw4w9WgXcQ".into(),
                0
            )))))
        );
        assert_eq!(read(&packed("--quit")), Some(None));
        let long = "a".repeat(MAX_LEN + 1);
        assert_eq!(read(&packed(&long)), Some(None));
        let bytes = [0xff, 0xfe];
        let not_text = COPYDATASTRUCT {
            lpData: bytes.as_ptr().cast_mut().cast(),
            cbData: 2,
            ..play
        };
        assert_eq!(read(&not_text), Some(None));
        let empty = COPYDATASTRUCT {
            lpData: std::ptr::null_mut(),
            cbData: 0,
            ..play
        };
        assert_eq!(read(&empty), Some(None));
        assert_eq!(read(&COPYDATASTRUCT { dwData: 1, ..play }), None);
        // SAFETY: a null lparam is read as none.
        assert_eq!(unsafe { handed_over(0) }, None);
    }
}
