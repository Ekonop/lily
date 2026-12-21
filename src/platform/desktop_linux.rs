//! The desktop-wide settings Lily follows: light or dark apps, the accent
//! colour, battery saving, the screen staying awake, opening links, and the
//! heap being given back after a heavy page.
//!
//! Linux has no one place for most of these, so each is read from the desktop
//! that keeps it: KDE's `kdeglobals`, GTK's `settings.ini`, the XDG desktop
//! portal where it is the only source, and `/sys` for the battery.

use std::{
    ffi::OsStr,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

/// Lily's identifier on the desktop: the app id in its `.desktop` file, its
/// D-Bus name and its port's name.
#[allow(dead_code)] // part of the platform API; see docs/linux-port/PLAN.md
pub const APP_ID: &str = "io.github.ekonop.Lily";

/// Nothing to do: the app id comes from the desktop file that started Lily,
/// and a window is grouped by its WM_CLASS instead.
pub fn set_app_id() {}

/// Opens a checked web link, or one of the app's folders. Never anything
/// from outside, as the desktop runs whatever it's given.
pub fn shell_open(target: &OsStr) {
    let target = target.to_owned();
    // Its own thread: the opener can take a moment, and the UI thread should
    // not wait on it.
    std::thread::spawn(move || {
        let opened = Command::new("xdg-open")
            .arg(&target)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        if let Err(e) = opened {
            log::warn!("the desktop could not open it: {e}");
        }
    });
}

/// Reads the appearance and accent of the current desktop.
fn appearance() -> Option<Appearance> {
    static CACHE: OnceLock<Option<Appearance>> = OnceLock::new();
    *CACHE.get_or_init(|| {
        // The portal is authoritative on GNOME and is honoured by KDE too.
        if let Some(found) = portal_appearance() {
            return Some(found);
        }
        ini_appearance()
    })
}

#[derive(Clone, Copy)]
struct Appearance {
    dark: bool,
    accent: Option<u32>,
}

/// `org.freedesktop.appearance` from `org.freedesktop.portal.Settings`.
fn portal_appearance() -> Option<Appearance> {
    let out = Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--dest",
            "org.freedesktop.portal.Desktop",
            "--object-path",
            "/org/freedesktop/portal/desktop",
            "--method",
            "org.freedesktop.portal.Settings.Read",
            "org.freedesktop.appearance",
            "color-scheme",
        ])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    // `(<<uint32 1>>,)`: 1 is dark, 2 is light, 0 is no preference.
    let scheme = text
        .split("uint32 ")
        .nth(1)
        .and_then(|rest| rest.chars().next())?;
    let dark = scheme == '1';
    let accent = portal_accent();
    Some(Appearance { dark, accent })
}

fn portal_accent() -> Option<u32> {
    let out = Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--dest",
            "org.freedesktop.portal.Desktop",
            "--object-path",
            "/org/freedesktop/portal/desktop",
            "--method",
            "org.freedesktop.portal.Settings.Read",
            "org.freedesktop.appearance",
            "accent-color",
        ])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    // `(<<(ddd) 0.35, 0.42, 0.9>>,)`, three doubles from 0 to 1.
    let inside = text.split("(ddd)").nth(1)?.split(')').next()?;
    let parts: Vec<f64> = inside
        .split(',')
        .filter_map(|p| p.trim().parse().ok())
        .collect();
    if parts.len() != 3 {
        return None;
    }
    let channel = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
    Some((channel(parts[0]) << 16) | (channel(parts[1]) << 8) | channel(parts[2]))
}

/// Without a portal: KDE's `kdeglobals` and GTK's `settings.ini`, which is
/// what the desktop's own programs follow.
fn ini_appearance() -> Option<Appearance> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;

    if let Ok(kde) = std::fs::read_to_string(config.join("kdeglobals")) {
        let dark = kde_scheme_is_dark(&kde);
        let accent = kde_accent(&kde);
        if dark || accent.is_some() {
            return Some(Appearance { dark, accent });
        }
    }

    let gtk = std::fs::read_to_string(config.join("gtk-3.0/settings.ini"))
        .or_else(|_| std::fs::read_to_string(config.join("gtk-4.0/settings.ini")))
        .ok()?;
    let dark = gtk.contains("gtk-application-prefer-dark-theme=true")
        || gtk.contains("gtk-theme-name=Adwaita-dark")
        || gtk.contains("gtk-theme-name=Breeze-Dark");
    Some(Appearance {
        dark,
        accent: None,
    })
}

fn kde_scheme_is_dark(kdeglobals: &str) -> bool {
    match kdeglobals
        .lines()
        .find(|line| line.starts_with("ColorScheme="))
    {
        Some(line) => line.contains("Dark"),
        // No scheme named: the view background says it instead.
        None => kdeglobals
            .lines()
            .find(|line| line.starts_with("BackgroundNormal="))
            .and_then(|line| line.split('=').nth(1))
            .and_then(|value| {
                let mut channels = value.split(',').take(3).map(|c| c.trim().parse::<u32>().ok());
                let (r, g, b) = (channels.next()??, channels.next()??, channels.next()??);
                Some((r + g + b) / 3 < 128)
            })
            .unwrap_or(false),
    }
}

/// KDE's accent is `DecorationFocus` in `[Colors:View]`, a `r,g,b` triple.
fn kde_accent(kdeglobals: &str) -> Option<u32> {
    let line = kdeglobals
        .lines()
        .find(|line| line.starts_with("DecorationFocus="))?;
    let mut parts = line
        .split('=')
        .nth(1)?
        .split(',')
        .map(|c| c.trim().parse::<u32>().ok());
    let (r, g, b) = (
        parts.next()??.min(255),
        parts.next()??.min(255),
        parts.next()??.min(255),
    );
    Some((r << 16) | (g << 8) | b)
}

/// Whether the desktop's apps are in light mode, dark where it can't tell:
/// Lily's own look is dark, so a wrong guess should not paint it white.
pub fn apps_light() -> bool {
    appearance().is_some_and(|a| !a.dark)
}

/// The panel is as light as the apps are; there is no separate taskbar.
#[allow(dead_code)] // the Windows taskbar's own colour; the tray asks through apps_light.
pub fn taskbar_light() -> bool {
    apps_light()
}

/// The desktop's accent colour as `0xRRGGBB`, or none when it doesn't say.
pub fn accent_colour() -> Option<u32> {
    appearance().and_then(|a| a.accent)
}

/// Whether the machine is on battery and low, which is what Lily's power
/// saving follows: Windows' Battery Saver has no Linux equivalent, so on
/// battery below a fifth is the same bargain.
pub fn battery_saver() -> bool {
    let Ok(entries) = std::fs::read_dir("/sys/class/power_supply") else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let read = |name: &str| std::fs::read_to_string(path.join(name)).ok();
        let kind = read("type").unwrap_or_default();
        if kind.trim() != "Battery" {
            continue;
        }
        // Some batteries report `Unknown` while discharging.
        let status = read("status").unwrap_or_default();
        let discharging = matches!(status.trim(), "Discharging");
        let capacity = read("capacity")
            .and_then(|c| c.trim().parse::<u32>().ok())
            .unwrap_or(100);
        if discharging && capacity <= 20 {
            return true;
        }
    }
    false
}

/// Gives freed memory back to the system, as the queues and page caches hand
/// back what a heavy page took. It is best effort: glibc only trims the top
/// of the heap it can, which is what Windows' heap optimization does too.
pub fn trim_heap() {
    #[cfg(target_env = "gnu")]
    // SAFETY: malloc_trim only releases free memory back to the kernel.
    unsafe {
        libc::malloc_trim(0);
    }
}

/// The process keeping the screen awake, if one is running.
static INHIBIT: Mutex<Option<Child>> = Mutex::new(None);
/// Whether the screen is being kept awake, so a second call is free.
static AWAKE: AtomicBool = AtomicBool::new(false);

/// Keeps the display and the machine awake, or lets them sleep again.
///
/// Linux has no per-thread flag: an inhibitor is a process that holds an
/// idle lock for as long as it runs, so that is what is started and stopped.
pub fn keep_screen_on(on: bool) {
    if AWAKE.swap(on, Ordering::Relaxed) == on {
        return;
    }
    let mut held = match INHIBIT.lock() {
        Ok(held) => held,
        Err(poisoned) => poisoned.into_inner(),
    };
    if !on {
        if let Some(mut child) = held.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        return;
    }
    // The inhibitor is the sleep itself: while it runs, idle is blocked.
    match Command::new("systemd-inhibit")
        .args([
            "--what=idle",
            "--who=Lily",
            "--why=Playing music",
            "--mode=block",
            "sleep",
            "infinity",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => *held = Some(child),
        Err(e) => {
            log::warn!("could not keep the screen on: {e}");
            AWAKE.store(false, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_kde_dark_scheme_and_its_accent() {
        let kde = "[General]\nColorScheme=BreezeDark\n[Colors:View]\nDecorationFocus=41,104,184\n";
        assert!(kde_scheme_is_dark(kde));
        assert_eq!(kde_accent(kde), Some(0x2968b8));
    }

    #[test]
    fn reads_a_light_scheme_from_the_background() {
        let kde = "[Colors:View]\nBackgroundNormal=252,252,252\n";
        assert!(!kde_scheme_is_dark(kde));
        assert_eq!(kde_accent(kde), None);
    }
}
