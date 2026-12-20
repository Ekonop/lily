//! The taskbar's own playback buttons, over the window itself. A Linux
//! panel draws no buttons of its own on a window's preview, so there is
//! nothing to build: Lily's transport lives in the window, the tray menu and
//! MPRIS instead.

use crate::platform::tray::Action;

/// The four pictures Windows would put on the buttons.
pub type Glyphs = [String; 4];

/// Never built off Windows: `new` answers `None`, which the app expects for a
/// taskbar that has no room for buttons.
pub struct ThumbBar {
    _private: (),
}

impl ThumbBar {
    pub fn new(
        _hwnd: *mut std::ffi::c_void,
        _glyphs: Glyphs,
        _size: u32,
        _on_action: impl Fn(Action) + 'static,
    ) -> Option<Self> {
        None
    }

    pub fn set_state(&self, _has_track: bool, _playing: bool) {}

    pub fn redraw(&self, _size: u32) {}
}
