//! The tray icon, through StatusNotifierItem: the same menu Windows shows,
//! carried by whichever panel the desktop runs.
//!
//! The item lives on a thread of its own, as its D-Bus service does, so the
//! menu only posts the action it was asked for. The app's own callbacks run
//! on the UI thread, which drains those posts on a timer, and keeps the
//! snapshot the menu draws from up to date.

use std::{
    cell::RefCell,
    sync::{
        Arc, Mutex,
        mpsc::{Sender, channel},
    },
    time::Duration,
};

use ksni::blocking::TrayMethods;
use slint::{Timer, TimerMode};

use crate::i18n::tr;

/// By which a second launch finds this copy.
pub const CLASS: &str = "io.github.ekonop.Lily";

#[derive(Clone)]
#[allow(dead_code)] // the panel's menu reaches the rest; hotkeys and power add the others in phase 4.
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
    /// The desktop's look changed, light or dark among them.
    SettingChanged,
    /// Battery saving turned on or off.
    PowerChanged,
    /// The desktop is ending the session; run straight away.
    EndSession,
}

/// Read as the menu opens.
#[derive(Default, Clone, Copy)]
pub struct MenuState {
    pub shown: bool,
    pub mini_open: bool,
    pub playing: bool,
    pub has_track: bool,
}

/// What the tray's thread shares with the UI thread.
struct Shared {
    /// Actions the menu was asked for, drained on the UI thread.
    actions: Sender<Action>,
    /// The snapshot the menu draws from, refreshed on the UI thread.
    state: Mutex<MenuState>,
    tip: Mutex<String>,
    shown: Mutex<bool>,
}

impl Shared {
    fn act(&self, action: Action) {
        // The UI thread's receiver polls this; a failure only means the tray
        // outlived the app, which is the end of it anyway.
        let _ = self.actions.send(action);
    }

    fn snapshot(&self) -> MenuState {
        *lock(&self.state)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// The item the panel draws. Every method may run on the tray's thread, so
/// it only posts actions and reads the snapshot.
struct Item {
    shared: Arc<Shared>,
    icon: Vec<ksni::Icon>,
}

impl ksni::Tray for Item {
    fn id(&self) -> String {
        CLASS.to_owned()
    }

    fn title(&self) -> String {
        match lock(&self.shared.tip) {
            tip if !tip.is_empty() => tip.clone(),
            _ => "Lily".to_owned(),
        }
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        self.icon.clone()
    }

    fn icon_name(&self) -> String {
        // A panel that ignores the pixmap above looks this name up in the
        // icon theme, where the installed desktop entry's icon lives.
        crate::platform::APP_ID.to_owned()
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        // A click on the icon shows Lily, as Windows' double click does.
        self.shared.act(Action::Show);
    }

    fn secondary_activate(&mut self, _x: i32, _y: i32) {
        self.shared.act(Action::Toggle);
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        let state = self.shared.snapshot();
        let shared = self.shared.clone();
        let item = |label: String, enabled: bool, action: Action| {
            let shared = shared.clone();
            // The menu is rebuilt every time it opens, so the action is
            // cloned into the closure rather than borrowed.
            let action = std::cell::RefCell::new(Some(action));
            ksni::menu::StandardItem {
                label,
                enabled,
                activate: Box::new(move |_this: &mut Self| {
                    if let Some(action) = action.borrow_mut().take() {
                        shared.act(action);
                    }
                }),
                ..Default::default()
            }
            .into()
        };
        vec![
            item(
                if state.shown {
                    tr!("Hide Lily").to_string()
                } else {
                    tr!("Show Lily").to_string()
                },
                true,
                Action::Toggle,
            ),
            item(
                if state.mini_open {
                    tr!("Close mini player").to_string()
                } else {
                    tr!("Mini player").to_string()
                },
                true,
                Action::MiniPlayer,
            ),
            ksni::MenuItem::Separator,
            item(
                if state.playing {
                    tr!("Pause").to_string()
                } else {
                    tr!("Play").to_string()
                },
                state.has_track,
                Action::PlayPause,
            ),
            item(tr!("Next").to_string(), state.has_track, Action::Next),
            item(tr!("Previous").to_string(), state.has_track, Action::Previous),
            ksni::MenuItem::Separator,
            item(tr!("Quit").to_string(), true, Action::Quit),
        ]
    }
}

/// The live tray's action queue, so a second instance can ask this copy for
/// its window without holding anything of the app's.
static ACTIONS: Mutex<Option<Sender<Action>>> = Mutex::new(None);

/// Asks the running copy to show its window, which is what a second launch
/// and a shortcut ask for.
pub fn show_self() {
    post(Action::Show);
}

/// Runs a command a second launch asked for, as if the menu had picked it.
pub fn launch(command: crate::launch::Command) {
    post(Action::Launch(command));
}

/// Runs an action from outside the tray: the global-shortcut portal's thread
/// posts the command a shortcut stands for.
pub(crate) fn post_action(action: Action) {
    post(action);
}

fn post(action: Action) {
    let sender = match ACTIONS.lock() {
        Ok(sender) => sender.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    };
    if let Some(sender) = sender {
        let _ = sender.send(action);
    }
}

pub struct Tray {
    shared: Arc<Shared>,
    service: RefCell<Option<ksni::blocking::Handle<Item>>>,
    /// Drains the menu's actions on the UI thread; held so it keeps running.
    pump: RefCell<Option<Timer>>,
}

impl Tray {
    /// The icon shows once `set_visible` asks.
    pub fn new(
        on_action: impl Fn(Action) + 'static,
        menu_state: impl Fn() -> MenuState + 'static,
    ) -> Option<Self> {
        let (actions, posts) = channel();
        let shared = Arc::new(Shared {
            actions,
            state: Mutex::new(MenuState::default()),
            tip: Mutex::new("Lily".to_owned()),
            shown: Mutex::new(false),
        });
        if let Ok(mut slot) = ACTIONS.lock() {
            *slot = Some(shared.actions.clone());
        }
        // Every tick: run what the menu asked for, then refresh the snapshot
        // the menu draws from, so the panel's menu is never a state behind.
        let pump = Timer::default();
        let ticking = shared.clone();
        let mut last = MenuState::default();
        pump.start(TimerMode::Repeated, Duration::from_millis(80), move || {
            while let Ok(action) = posts.try_recv() {
                on_action(action);
            }
            let now = menu_state();
            if !same_state(last, now) {
                last = now;
                if let Ok(mut state) = ticking.state.lock() {
                    *state = now;
                }
            }
        });
        Some(Self {
            shared,
            service: RefCell::new(None),
            pump: RefCell::new(Some(pump)),
        })
    }

    /// Grabs for global shortcuts are held by the desktop, so there is no
    /// window to hand over.
    pub fn hwnd(&self) -> crate::platform::hotkeys::HWND {
        std::ptr::null_mut()
    }

    pub fn set_visible(&self, visible: bool) {
        if let Ok(mut shown) = self.shared.shown.lock() {
            *shown = visible;
        }
        let mut service = self.service.borrow_mut();
        if visible && service.is_none() {
            let item = Item {
                shared: self.shared.clone(),
                icon: icon_pixmap(),
            };
            match item.spawn() {
                Ok(handle) => *service = Some(handle),
                Err(e) => log::warn!("could not put Lily in the tray: {e}"),
            }
        } else if !visible {
            if let Some(handle) = service.take() {
                handle.shutdown().wait();
            }
        }
    }

    /// Kept for the icon's next showing when it's hidden.
    pub fn set_tip(&self, text: &str) {
        if let Ok(mut tip) = self.shared.tip.lock() {
            *tip = text.to_owned();
        }
        if let Some(handle) = self.service.borrow().as_ref() {
            let _ = handle.update(|_| {});
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        if let Some(handle) = self.service.borrow_mut().take() {
            handle.shutdown().wait();
        }
        self.pump.borrow_mut().take();
        if let Ok(mut slot) = ACTIONS.lock() {
            *slot = None;
        }
    }
}

fn same_state(a: MenuState, b: MenuState) -> bool {
    a.shown == b.shown
        && a.mini_open == b.mini_open
        && a.playing == b.playing
        && a.has_track == b.has_track
}

/// Lily's own icon, drawn from the SVG the app ships, in the sizes a panel
/// asks for.
fn icon_pixmap() -> Vec<ksni::Icon> {
    const SVG: &[u8] = include_bytes!("../../icons/icon.svg");
    let Ok(tree) = resvg::usvg::Tree::from_data(SVG, &resvg::usvg::Options::default()) else {
        return Vec::new();
    };
    [16u32, 22, 24, 32, 48, 64]
        .into_iter()
        .filter_map(|size| {
            let mut pixmap = resvg::tiny_skia::Pixmap::new(size, size)?;
            let scale = size as f32 / tree.size().width();
            resvg::render(
                &tree,
                resvg::tiny_skia::Transform::from_scale(scale, scale),
                &mut pixmap.as_mut(),
            );
            // StatusNotifierItem wants ARGB in network byte order.
            let mut data = Vec::with_capacity((size * size * 4) as usize);
            for pixel in pixmap.pixels() {
                let c = pixel.demultiply();
                data.extend_from_slice(&[c.alpha(), c.red(), c.green(), c.blue()]);
            }
            Some(ksni::Icon {
                width: size as i32,
                height: size as i32,
                data,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_icon_is_drawn_in_the_sizes_a_panel_asks_for() {
        let icons = icon_pixmap();
        assert_eq!(icons.len(), 6);
        for icon in &icons {
            assert_eq!(icon.data.len(), (icon.width * icon.height * 4) as usize);
        }
    }

    #[test]
    fn states_compare_by_what_the_menu_shows() {
        let a = MenuState {
            shown: true,
            ..Default::default()
        };
        assert!(same_state(a, a));
        assert!(!same_state(a, MenuState::default()));
    }
}
