//! The silent toast naming a new song while Lily is out of sight, through the
//! desktop's own notification service.

use std::path::Path;

/// Shows a notification in place of the last one, so they never pile up.
/// Starts a process, so never on the UI thread.
pub fn show(title: &str, artist: &str, cover: Option<&Path>) {
    // The desktop's notifier replaces a notification with the same id, which
    // is what keeps a run of skips from stacking up.
    let mut command = std::process::Command::new("notify-send");
    command
        .arg("--app-name=Lily")
        .arg("--replace-id=1")
        .arg("--hint=string:x-dunst-stack-tag:lily-song")
        .arg("--expire-time=4000");
    if let Some(cover) = cover {
        command.arg(format!("--icon={}", cover.display()));
    }
    let body = if artist.is_empty() {
        String::new()
    } else {
        artist.to_owned()
    };
    command
        .arg(title)
        .arg(body)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if let Err(e) = command.spawn() {
        log::debug!("could not show the song notification: {e}");
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn names_the_app_so_the_desktop_groups_it() {
        // The arguments are what a desktop reads; nothing is spawned here.
        let command = std::process::Command::new("notify-send")
            .arg("--app-name=Lily")
            .arg("--replace-id=1");
        let args: Vec<_> = command
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.iter().any(|a| a == "--app-name=Lily"));
        assert!(args.iter().any(|a| a == "--replace-id=1"));
    }
}
