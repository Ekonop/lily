//! Desktop integration: tray, global hotkeys, media overlay, taskbar buttons,
//! toasts, start at sign-in, single instance, jump list, file dialogs, network
//! changes and encrypted storage.
//!
//! Each area is its own module with one implementation per desktop. The
//! module path and its public items are the same everywhere, so callers in
//! `app/` never name a platform.

pub mod autostart;
pub mod clipboard;
pub mod file_dialog;
pub mod fs;
#[cfg(not(windows))]
pub mod gtk_host;
pub mod hotkeys;
pub mod jump_list;
pub mod locale;
pub mod media_controls;
#[cfg(windows)]
pub mod media_foundation;
pub mod network;
pub mod romanise;
pub mod secret;
pub mod single_instance;
pub mod thumbbar;
pub mod toast;
pub mod tray;

#[cfg(windows)]
#[path = "desktop_windows.rs"]
mod desktop;

#[cfg(not(windows))]
#[path = "desktop_linux.rs"]
mod desktop;

pub use desktop::*;

#[cfg(windows)]
pub use tray::wide;
