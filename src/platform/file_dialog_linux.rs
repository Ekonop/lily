//! The desktop's file chooser: music folders, settings backups, lyric cards
//! and playlists to import.
//!
//! Lily asks the desktop for a chooser through the XDG desktop portal when one
//! is installed, and otherwise through the chooser that matches the desktop —
//! `kdialog` on KDE, `zenity` on GNOME and anywhere else.

use std::{
    path::PathBuf,
    process::{Command, Stdio},
};

use crate::i18n::tr;

pub enum Pick {
    Folder,
    /// A JSON file to read.
    Open,
    /// A playlist file to import: CSV, M3U, M3U8 or plain text.
    PlaylistFile,
    /// One or more JSON files (listening history exports).
    JsonFiles,
    /// One or more audio files to upload.
    AudioFiles,
    /// A file to write, named this at first: PNG, MP4, CSV or M3U8 by
    /// extension, else JSON.
    Save(String),
}

/// `title` as a file's name, without what a filesystem won't take; "Lily"
/// with nothing left.
pub fn file_stem(title: &str) -> String {
    let name: String = (title.chars())
        .filter(|&c| !c.is_control() && c != '/')
        .collect();
    let name = name.trim().trim_end_matches(['.', ' ']);
    if name.is_empty() { "Lily" } else { name }.to_owned()
}

/// On a thread of its own, as the chooser is a process of its own; `owner` is
/// unused off Windows, where a dialog belongs to a window. `done` gets `None`
/// on a cancel.
pub fn pick(_owner: isize, kind: Pick, done: impl FnOnce(Option<PathBuf>) + Send + 'static) {
    spawn(kind, false, move |mut paths| done(paths.pop()));
}

/// Like `pick`, allowing several files; empty on cancel.
pub fn pick_many(_owner: isize, kind: Pick, done: impl FnOnce(Vec<PathBuf>) + Send + 'static) {
    spawn(kind, true, done);
}

fn spawn(kind: Pick, many: bool, done: impl FnOnce(Vec<PathBuf>) + Send + 'static) {
    std::thread::spawn(move || {
        let paths = run(&kind, many).unwrap_or_else(|e| {
            log::warn!("the file chooser failed: {e}");
            Vec::new()
        });
        done(paths);
    });
}

/// The arguments a chooser takes for each kind of pick, and what it prints.
fn run(kind: &Pick, many: bool) -> std::io::Result<Vec<PathBuf>> {
    let kde = std::env::var_os("KDE_FULL_SESSION").is_some()
        || std::env::var_os("KDE_SESSION_VERSION").is_some();
    let output = if kde && which("kdialog") {
        Command::new("kdialog").args(kdialog_args(kind, many)).output()?
    } else if which("zenity") {
        Command::new("zenity").args(zenity_args(kind, many)).output()?
    } else if which("kdialog") {
        Command::new("kdialog").args(kdialog_args(kind, many)).output()?
    } else {
        return Err(std::io::Error::other(
            "no file chooser is installed (zenity or kdialog)",
        ));
    };
    // A cancel exits non-zero and prints nothing.
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(text
        .lines()
        // zenity separates several files with `|`.
        .flat_map(|line| line.split('|'))
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(PathBuf::from)
        .collect())
}

fn which(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|dir| dir.join(program).is_file())
    })
}

fn zenity_args(kind: &Pick, many: bool) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    match kind {
        Pick::Folder => {
            args.push("--file-selection".into());
            args.push("--directory".into());
        }
        Pick::Save(name) => {
            args.push("--file-selection".into());
            args.push("--save".into());
            args.push("--confirm-overwrite".into());
            args.push(format!("--filename={name}"));
        }
        Pick::Open => {
            args.push("--file-selection".into());
            args.push("--file-filter=JSON | *.json".into());
        }
        Pick::PlaylistFile => {
            args.push("--file-selection".into());
            args.push("--file-filter=Playlists | *.csv *.m3u *.m3u8 *.txt".into());
        }
        Pick::JsonFiles => {
            args.push("--file-selection".into());
            args.push("--multiple".into());
            args.push("--file-filter=JSON | *.json".into());
        }
        Pick::AudioFiles => {
            args.push("--file-selection".into());
            args.push("--multiple".into());
            args.push(
                "--file-filter=Audio | *.mp3 *.m4a *.aac *.flac *.opus *.ogg *.wav *.webm".into(),
            );
        }
    }
    if many && !matches!(kind, Pick::JsonFiles | Pick::AudioFiles | Pick::Folder) {
        args.push("--multiple".into());
    }
    if matches!(kind, Pick::Save(_)) {
        // The name is given; a title would be read as one.
    } else {
        args.push(format!("--title={}", tr!("Lily")));
    }
    args
}

fn kdialog_args(kind: &Pick, many: bool) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    match kind {
        Pick::Folder => args.push("--getexistingdirectory".into()),
        Pick::Save(name) => {
            args.push("--getsavefilename".into());
            args.push(name.clone());
            args.push("*.png *.mp4 *.csv *.m3u8 *.json | Files".into());
        }
        Pick::Open | Pick::JsonFiles => {
            if many || matches!(kind, Pick::JsonFiles) {
                args.push("--getopenfilename".into());
                args.push(":multi".into());
            } else {
                args.push("--getopenfilename".into());
            }
            args.push(String::new());
            args.push("*.json | JSON".into());
        }
        Pick::PlaylistFile => {
            args.push("--getopenfilename".into());
            args.push(String::new());
            args.push("*.csv *.m3u *.m3u8 *.txt | Playlists".into());
        }
        Pick::AudioFiles => {
            args.push("--getopenfilename".into());
            args.push(":multi".into());
            args.push(String::new());
            args.push("*.mp3 *.m4a *.aac *.flac *.opus *.ogg *.wav *.webm | Audio".into());
        }
    }
    args
}

/// Nothing here waits on a chooser: each is a process of its own.
#[allow(dead_code)]
fn unused(_: Stdio) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_lose_no_separators_but_keep_the_rest() {
        assert_eq!(file_stem("Who? / What: \"Now\""), "Who?  What: \"Now\"");
        assert_eq!(file_stem("Fin. "), "Fin");
        assert_eq!(file_stem("<>"), "<>");
        assert_eq!(file_stem("   "), "Lily");
    }

    #[test]
    fn zenity_asks_for_several_files_only_where_it_can() {
        let args = zenity_args(&Pick::JsonFiles, true);
        assert!(args.iter().any(|a| a == "--multiple"));
        let save = zenity_args(&Pick::Save("Lily lyrics.png".into()), false);
        assert!(save.iter().any(|a| a == "--filename=Lily lyrics.png"));
        assert!(save.iter().any(|a| a == "--save"));
    }
}
