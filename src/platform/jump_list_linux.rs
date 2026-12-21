//! The taskbar menu's own list of commands. Linux panels have no jump list,
//! so there is nothing to write: the same commands are in the tray menu and
//! in Lily's own window.

use std::path::PathBuf;

/// Passed to the helper copy that writes the list on Windows.
pub const UPDATE_ARG: &str = "--update-jump-list";
/// The file that copy stamps.
pub const STAMP: &str = "jump-list.stamp";

/// Nothing to do: no panel keeps a per-app task list.
pub fn ensure_updated() {}

/// Nothing to do; see `ensure_updated`.
pub fn write_now() {}

/// Where the stamp would live, kept so settings can sweep it.
#[allow(dead_code)] // part of the platform API; see docs/linux-port/PLAN.md
pub fn stamp_path(data_dir: &PathBuf) -> PathBuf {
    data_dir.join(STAMP)
}
