//! Previous, play/pause and next under the taskbar preview, drawn from Lily's icons.
//! Clicks come in as `WM_COMMAND`, so the window's subclassed to hear them.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

use resvg::{tiny_skia, usvg};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance},
        UI::{
            Shell::{
                DefSubclassProc, ITaskbarList3, RemoveWindowSubclass, SetWindowSubclass, THB_FLAGS,
                THB_ICON, THB_TOOLTIP, THBF_DISABLED, THBF_ENABLED, THBN_CLICKED, THUMBBUTTON,
                TaskbarList,
            },
            WindowsAndMessaging::{
                CreateIconFromResourceEx, DestroyIcon, HICON, LR_DEFAULTCOLOR,
                RegisterWindowMessageW, WM_COMMAND,
            },
        },
    },
    core::w,
};

use super::{
    media_foundation::{ComGuard, init_com},
    tray::Action,
};
use crate::i18n::tr;

const SUBCLASS_ID: usize = 1;
/// Lily's icons are drawn on a 24-unit square.
const VIEWBOX: f32 = 24.0;

/// Lily's previous, play, pause and next glyphs, as SVG path data.
pub type Glyphs = [String; 4];

struct Inner {
    taskbar: ITaskbarList3,
    hwnd: HWND,
    on_action: Box<dyn Fn(Action)>,
    /// Sent as the window's taskbar button is made: on first showing, coming
    /// back from the tray and after Explorer restarts, each wanting the buttons again.
    button_created: u32,
    glyphs: Glyphs,
    icons: RefCell<Icons>,
    /// Whether there's a track, and whether it's playing.
    state: Cell<(bool, bool)>,
}

thread_local! {
    // Shared borrows only, as a COM call out can pump messages back in.
    static BAR: RefCell<Option<Rc<Inner>>> = const { RefCell::new(None) };
}

/// Drawn for one size and taskbar colour.
struct Icons {
    size: u32,
    light: bool,
    /// Previous, play, pause, next.
    handles: [HICON; 4],
}

impl Icons {
    fn draw(glyphs: &Glyphs, size: u32, light: bool) -> Self {
        let handles = std::array::from_fn(|i| icon(&glyphs[i], size, light).unwrap_or_default());
        Self {
            size,
            light,
            handles,
        }
    }
}

impl Drop for Icons {
    fn drop(&mut self) {
        for icon in self.handles.into_iter().filter(|icon| !icon.is_invalid()) {
            // SAFETY: each icon was made by `icon` and is destroyed once.
            let _ = unsafe { DestroyIcon(icon) };
        }
    }
}

impl Inner {
    fn buttons(&self) -> [THUMBBUTTON; 3] {
        let (has_track, playing) = self.state.get();
        let [previous, play, pause, next] = self.icons.borrow().handles;
        let flags = if has_track {
            THBF_ENABLED
        } else {
            THBF_DISABLED
        };
        let middle = if playing {
            (pause, tr!("Pause"))
        } else {
            (play, tr!("Play"))
        };
        let mut id = 0;
        [(previous, tr!("Previous")), middle, (next, tr!("Next"))].map(|(icon, tip)| {
            let button = THUMBBUTTON {
                dwMask: THB_ICON | THB_TOOLTIP | THB_FLAGS,
                iId: id,
                hIcon: icon,
                szTip: super::tray::tip(tip),
                dwFlags: flags,
                ..Default::default()
            };
            id += 1;
            button
        })
    }

    /// Adds the buttons, or updates them where the taskbar already has them.
    fn add(&self) {
        let buttons = self.buttons();
        // SAFETY: `hwnd` is the live window this thread subclassed, and the
        // buttons and the icons they name outlive both calls.
        let shown = unsafe {
            self.taskbar
                .ThumbBarAddButtons(self.hwnd, &buttons)
                .or_else(|_| self.taskbar.ThumbBarUpdateButtons(self.hwnd, &buttons))
        };
        if let Err(e) = shown {
            log::debug!("could not add the taskbar buttons: {e}");
        }
    }

    fn update(&self) {
        let buttons = self.buttons();
        // SAFETY: as in `add`.
        if let Err(e) = unsafe { self.taskbar.ThumbBarUpdateButtons(self.hwnd, &buttons) } {
            log::debug!("could not update the taskbar buttons: {e}");
        }
    }
}

unsafe extern "system" fn subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    // Can run during thread-local teardown, as the window outlives `main`.
    if let Some(bar) = BAR.try_with(|bar| bar.borrow().clone()).ok().flatten() {
        let clicked = msg == WM_COMMAND && (wparam.0 >> 16) as u32 & 0xffff == THBN_CLICKED;
        let action = match wparam.0 & 0xffff {
            0 => Some(Action::Previous),
            1 => Some(Action::PlayPause),
            2 => Some(Action::Next),
            _ => None,
        };
        if clicked && let Some(action) = action {
            // Once winit's window procedure has returned, as the tray's are.
            slint::Timer::single_shot(Duration::ZERO, move || (bar.on_action)(action));
            return LRESULT(0);
        }
        // 0 if registering failed, which no message is.
        if msg == bar.button_created && msg != 0 {
            bar.add();
        }
    }
    // SAFETY: the arguments are the ones Windows passed in.
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

/// Removes the buttons' hook from the window as it drops.
pub struct ThumbBar {
    hwnd: HWND,
    // Dropped after `drop` lets go of the taskbar object, so COM outlives it.
    _com: ComGuard,
}

impl ThumbBar {
    /// On the UI thread, which COM joins as a single-threaded apartment, as
    /// the taskbar object wants and WebView2 wants too.
    pub fn new(
        hwnd: *mut std::ffi::c_void,
        glyphs: Glyphs,
        size: u32,
        on_action: impl Fn(Action) + 'static,
    ) -> Option<Self> {
        let hwnd = HWND(hwnd);
        let com = init_com(COINIT_APARTMENTTHREADED)
            .map_err(|e| log::warn!("COM didn't start for the taskbar buttons: {e}"))
            .ok()?;
        // SAFETY: COM is up on this thread for as long as `com` is held,
        // which outlives the taskbar object in `BAR`.
        let taskbar = unsafe {
            CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER)
                .and_then(|taskbar: ITaskbarList3| taskbar.HrInit().map(|()| taskbar))
        }
        .map_err(|e| log::warn!("no taskbar for its buttons: {e}"))
        .ok()?;
        // SAFETY: the string is a NUL-terminated literal.
        let button_created = unsafe { RegisterWindowMessageW(w!("TaskbarButtonCreated")) };
        let icons = Icons::draw(&glyphs, size, super::taskbar_light());
        let inner = Rc::new(Inner {
            taskbar,
            hwnd,
            on_action: Box::new(on_action),
            button_created,
            glyphs,
            icons: RefCell::new(icons),
            state: Cell::new((false, false)),
        });
        BAR.set(Some(Rc::clone(&inner)));
        // SAFETY: `hwnd` is this thread's live window; the hook is removed on drop.
        if !unsafe { SetWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID, 0) }.as_bool() {
            log::warn!("could not hook the window for its taskbar buttons");
            BAR.take();
            return None;
        }
        // The taskbar button may be made already, its message gone by.
        inner.add();
        Some(Self { hwnd, _com: com })
    }

    /// Updates the buttons when there's a track to play, or it plays or pauses.
    pub fn set_state(&self, has_track: bool, playing: bool) {
        BAR.with_borrow(|bar| {
            if let Some(bar) = bar
                && bar.state.replace((has_track, playing)) != (has_track, playing)
            {
                bar.update();
            }
        });
    }

    /// Redraws the icons for a new size or taskbar colour.
    pub fn redraw(&self, size: u32) {
        let Some(bar) = BAR.with_borrow(Clone::clone) else {
            return;
        };
        let light = super::taskbar_light();
        let drawn = bar.icons.borrow();
        if (drawn.size, drawn.light) == (size, light) {
            return;
        }
        drop(drawn);
        let old = bar.icons.replace(Icons::draw(&bar.glyphs, size, light));
        bar.update();
        // Only once the taskbar holds the new ones.
        drop(old);
    }
}

impl Drop for ThumbBar {
    fn drop(&mut self) {
        // SAFETY: the same window, procedure and ID it was hooked with.
        let _ = unsafe { RemoveWindowSubclass(self.hwnd, Some(subclass_proc), SUBCLASS_ID) };
        let _ = BAR.try_with(RefCell::take);
    }
}

/// One glyph as an icon, black on a light taskbar and white on a dark one.
fn icon(path: &str, size: u32, light: bool) -> Option<HICON> {
    let pixmap = rasterise(path, size)?;
    let grey = if light { 0 } else { 255 };
    let resource = icon_resource(size, grey, pixmap.pixels().iter().map(|p| p.alpha()));
    // SAFETY: `resource` is a whole 32-bit icon image of `size` pixels square.
    unsafe {
        CreateIconFromResourceEx(
            &resource,
            true,
            0x0003_0000,
            size as i32,
            size as i32,
            LR_DEFAULTCOLOR,
        )
    }
    .ok()
}

fn rasterise(path: &str, size: u32) -> Option<tiny_skia::Pixmap> {
    let svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {VIEWBOX} {VIEWBOX}"><path d="{path}"/></svg>"#
    );
    let tree = usvg::Tree::from_str(&svg, &usvg::Options::default()).ok()?;
    let mut pixmap = tiny_skia::Pixmap::new(size, size)?;
    let scale = size as f32 / VIEWBOX;
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    Some(pixmap)
}

/// A 32-bit icon image as an .ico holds one: its header, bottom-up BGRA rows
/// of one grey at each pixel's alpha, then an empty AND mask.
fn icon_resource(size: u32, grey: u8, alpha: impl Iterator<Item = u8>) -> Vec<u8> {
    const HEADER: usize = 40;
    let side = size as usize;
    let mask = side.div_ceil(32) * 4 * side;
    let mut bytes = vec![0; HEADER + side * side * 4 + mask];
    bytes[0..4].copy_from_slice(&(HEADER as u32).to_le_bytes());
    bytes[4..8].copy_from_slice(&size.to_le_bytes());
    // Twice the height, counting the mask.
    bytes[8..12].copy_from_slice(&(size * 2).to_le_bytes());
    bytes[12..14].copy_from_slice(&1u16.to_le_bytes());
    bytes[14..16].copy_from_slice(&32u16.to_le_bytes());
    let rows = &mut bytes[HEADER..HEADER + side * side * 4];
    for (i, a) in alpha.take(side * side).enumerate() {
        let (y, x) = (i / side, i % side);
        let at = ((side - 1 - y) * side + x) * 4;
        rows[at..at + 4].copy_from_slice(&[grey, grey, grey, a]);
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_rows_run_bottom_up_with_a_mask() {
        // 2x2: top row opaque, bottom row clear.
        let bytes = icon_resource(2, 255, [255, 255, 0, 0].into_iter());
        assert_eq!(bytes.len(), 40 + 16 + 8);
        assert_eq!(&bytes[4..12], &[2, 0, 0, 0, 4, 0, 0, 0]);
        assert_eq!(&bytes[40..48], &[255, 255, 255, 0, 255, 255, 255, 0]);
        assert_eq!(&bytes[48..56], &[255; 8]);
        assert!(bytes[56..].iter().all(|&b| b == 0));
    }

    #[test]
    fn draws_lilys_glyphs() {
        // Lily's play glyph, its middle filled and corners clear.
        let play =
            "M8.5 7.1v9.8q0 1.6 1.36.76l7.78-4.82q1.36-.84 0-1.68L9.86 6.34Q8.5 5.5 8.5 7.1z";
        let pixmap = rasterise(play, 48).unwrap();
        let alpha = |x: u32, y: u32| pixmap.pixel(x, y).unwrap().alpha();
        assert_eq!(alpha(22, 24), 255);
        assert_eq!(alpha(0, 0), 0);
        assert_eq!(alpha(47, 47), 0);
        assert!(
            rasterise("not a path", 16).is_some_and(|p| p.pixels().iter().all(|p| p.alpha() == 0))
        );
    }
}
