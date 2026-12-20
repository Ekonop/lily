//! Starting Lily as Windows signs in, through a value under the Run key. The
//! registry is the setting itself, so Task Manager turning it off shows here too.

use std::path::Path;

use crate::launch::{AUTOSTART, TRAY};

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// Where Task Manager and Settings mark a Run value off, leaving it in place.
const APPROVED: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
/// The installer's uninstall removes this value too.
const NAME: &str = "Lily";

/// In the order Settings lists them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Autostart {
    Off,
    Open,
    Tray,
}

impl Autostart {
    pub const ALL: [Self; 3] = [Self::Off, Self::Open, Self::Tray];

    pub fn read() -> Self {
        let user = windows_registry::CURRENT_USER;
        let approved = user
            .open(APPROVED)
            .and_then(|key| key.get_value(NAME))
            .ok()
            .is_none_or(|flags| approved(&flags));
        user.open(RUN)
            .and_then(|key| key.get_string(NAME))
            .ok()
            .filter(|_| approved)
            .map_or(Self::Off, |command| Self::of_command(&command))
    }

    pub fn write(self) -> std::io::Result<()> {
        let user = windows_registry::CURRENT_USER;
        let key = user.create(RUN)?;
        match self.command(&std::env::current_exe()?) {
            Some(command) => {
                key.set_string(NAME, command)?;
                // Else a switch-off from Task Manager would still hold it back.
                if let Ok(approved) = user.options().read().write().open(APPROVED) {
                    let _ = approved.remove_value(NAME);
                }
            }
            None => key.remove_value(NAME)?,
        }
        Ok(())
    }

    fn command(self, exe: &Path) -> Option<String> {
        let exe = exe.display();
        match self {
            Self::Off => None,
            Self::Open => Some(format!("\"{exe}\" {AUTOSTART}")),
            Self::Tray => Some(format!("\"{exe}\" {AUTOSTART} {TRAY}")),
        }
    }

    /// Any value counts as on, as one written by hand still starts Lily.
    fn of_command(command: &str) -> Self {
        // Past the quoted exe, whose folder could hold anything.
        let args = command.rsplit_once('"').map_or(command, |(_, args)| args);
        if args.split_whitespace().any(|arg| arg == TRAY) {
            Self::Tray
        } else {
            Self::Open
        }
    }
}

/// Task Manager's mark: an even first byte is on, an odd one off.
fn approved(flags: &[u8]) -> bool {
    flags.first().is_none_or(|flag| flag % 2 == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_task_managers_mark() {
        assert!(approved(&[2, 0, 0, 0]));
        assert!(!approved(&[3, 0, 0, 0, 0x56, 0x84]));
        assert!(approved(&[]));
    }

    #[test]
    fn commands_read_back_as_written() {
        let exe = Path::new(r"C:\Users\a --tray b\Lily\lily.exe");
        assert_eq!(Autostart::Off.command(exe), None);
        for choice in [Autostart::Open, Autostart::Tray] {
            let command = choice.command(exe).unwrap();
            assert!(command.starts_with(r#""C:\Users\a --tray b\Lily\lily.exe" --autostart"#));
            assert_eq!(Autostart::of_command(&command), choice);
        }
        assert_eq!(Autostart::of_command(r"C:\lily.exe"), Autostart::Open);
        assert_eq!(
            Autostart::of_command(r"C:\lily.exe --autostart --tray"),
            Autostart::Tray
        );
    }
}
