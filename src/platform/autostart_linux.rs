//! Starting Lily as the desktop signs in, through a `.desktop` file in
//! `~/.config/autostart`. That file is the setting itself, so a desktop's own
//! "startup applications" page shows and changes the same thing.

use std::{
    io,
    path::{Path, PathBuf},
};

use crate::launch::{AUTOSTART, TRAY};

/// In the order Settings lists them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Autostart {
    Off,
    Open,
    Tray,
}

impl Autostart {
    pub const ALL: [Self; 3] = [Self::Off, Self::Open, Self::Tray];

    /// The autostart file, which every desktop reads from here.
    fn path() -> PathBuf {
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        config.join("autostart/lily.desktop")
    }

    pub fn read() -> Self {
        std::fs::read_to_string(Self::path())
            .ok()
            .map_or(Self::Off, |text| Self::of_entry(&text))
    }

    pub fn write(self) -> io::Result<()> {
        let path = Self::path();
        if self == Self::Off {
            return match std::fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            };
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let exe = std::env::current_exe()?;
        std::fs::write(&path, self.entry(&exe))
    }

    /// The file a desktop runs at sign-in.
    fn entry(self, exe: &Path) -> String {
        let arguments = match self {
            Self::Off => return String::new(),
            Self::Open => AUTOSTART,
            Self::Tray => &format!("{AUTOSTART} {TRAY}"),
        };
        format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name=Lily\n\
             Comment=A native YouTube Music client\n\
             Exec=\"{}\" {arguments}\n\
             Terminal=false\n\
             X-GNOME-Autostart-enabled=true\n\
             X-KDE-autostart-after=panel\n",
            exe.display()
        )
    }

    /// Any entry counts as on, as one written by hand still starts Lily.
    fn of_entry(text: &str) -> Self {
        let Some(exec) = text
            .lines()
            .find_map(|line| line.strip_prefix("Exec="))
        else {
            return Self::Off;
        };
        // Past the quoted exe, whose folder could hold anything.
        let args = exec.rsplit_once('"').map_or(exec, |(_, args)| args);
        if args.split_whitespace().any(|arg| arg == TRAY) {
            Self::Tray
        } else if args.split_whitespace().any(|arg| arg == AUTOSTART) {
            Self::Open
        } else {
            Self::Open
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_read_back_as_written() {
        let exe = Path::new("/home/u --tray x/Lily/lily");
        for choice in [Autostart::Open, Autostart::Tray] {
            let entry = choice.entry(exe);
            assert_eq!(Autostart::of_entry(&entry), choice);
        }
        assert_eq!(Autostart::of_entry(""), Autostart::Off);
        assert_eq!(
            Autostart::of_entry("[Desktop Entry]\nExec=/usr/bin/lily --autostart --tray\n"),
            Autostart::Tray
        );
        assert_eq!(
            Autostart::of_entry("[Desktop Entry]\nExec=/usr/bin/lily\n"),
            Autostart::Open
        );
    }
}
