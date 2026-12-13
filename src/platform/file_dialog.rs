//! Windows' file dialogs: music folders, settings backups, lyric cards and
//! playlists to import.

use std::path::PathBuf;

use windows::{
    Win32::{
        Foundation::HWND,
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
            CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
        },
        UI::Shell::{
            Common::COMDLG_FILTERSPEC, FOS_ALLOWMULTISELECT, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS,
            FileOpenDialog, FileSaveDialog, IFileDialog, IFileOpenDialog, IShellItem,
            SIGDN_FILESYSPATH,
        },
    },
    core::{HSTRING, Interface, PCWSTR, w},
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

/// `title` as a file's name, without what Windows won't take; "Lily" with
/// nothing left.
pub fn file_stem(title: &str) -> String {
    let name: String = (title.chars())
        .filter(|&c| !c.is_control() && !r#"\/:*?"<>|"#.contains(c))
        .collect();
    // Windows drops a name's trailing dots and spaces.
    let name = name.trim().trim_end_matches(['.', ' ']);
    if name.is_empty() { "Lily" } else { name }.to_owned()
}

/// On a thread of its own, as the dialog runs its own message loop; owned by
/// `owner` to stay in front of it. `done` gets `None` on a cancel.
pub fn pick(owner: isize, kind: Pick, done: impl FnOnce(Option<PathBuf>) + Send + 'static) {
    spawn(owner, kind, false, move |mut paths| done(paths.pop()));
}

/// Like `pick`, allowing multiple files via `FOS_ALLOWMULTISELECT`; empty on cancel.
pub fn pick_many(owner: isize, kind: Pick, done: impl FnOnce(Vec<PathBuf>) + Send + 'static) {
    spawn(owner, kind, true, done);
}

fn spawn(owner: isize, kind: Pick, multi: bool, done: impl FnOnce(Vec<PathBuf>) + Send + 'static) {
    std::thread::Builder::new()
        .name("file-dialog".into())
        .spawn(move || done(show(HWND(owner as *mut _), kind, multi)))
        .expect("file dialog thread spawns");
}

fn filter_for(kind: &Pick) -> (&'static str, PCWSTR, PCWSTR) {
    match kind {
        Pick::Save(file) if file.ends_with(".png") => (tr!("PNG picture"), w!("*.png"), w!("png")),
        Pick::Save(file) if file.ends_with(".mp4") => (tr!("MP4 video"), w!("*.mp4"), w!("mp4")),
        Pick::Save(file) if file.ends_with(".csv") => ("CSV", w!("*.csv"), w!("csv")),
        Pick::Save(file) if file.ends_with(".m3u8") => {
            (tr!("M3U8 playlist"), w!("*.m3u8"), w!("m3u8"))
        }
        Pick::PlaylistFile => (
            tr!("Playlist files"),
            w!("*.csv;*.m3u;*.m3u8;*.txt"),
            w!("csv"),
        ),
        Pick::AudioFiles => (
            tr!("Audio files"),
            w!("*.mp3;*.m4a;*.wma;*.flac;*.ogg"),
            w!("mp3"),
        ),
        Pick::Folder | Pick::Open | Pick::JsonFiles | Pick::Save(_) => {
            ("JSON", w!("*.json"), w!("json"))
        }
    }
}

/// Reads the filesystem path out of `item` and frees the COM string once.
/// Safety: must be called on a thread where COM is initialised.
unsafe fn item_path(item: &IShellItem) -> Option<PathBuf> {
    // SAFETY: `item` is a live COM object on an initialised thread; the display name
    // is copied into a `PathBuf` before being freed once with `CoTaskMemFree`.
    unsafe {
        let name = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path = name.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(name.0 as *const _));
        path
    }
}

/// What was picked, empty on a cancel; only an open dialog takes `multi`.
fn show(owner: HWND, kind: Pick, multi: bool) -> Vec<PathBuf> {
    // SAFETY: COM is up on this thread for the dialog's life, and the dialog
    // and its results are released before it shuts down. The filter's strings
    // outlive the dialog, and each path is copied out before its string is freed, once.
    unsafe {
        if CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE)
            .ok()
            .is_err()
        {
            return Vec::new();
        }
        let picked = (|| -> Option<Vec<PathBuf>> {
            let class = match kind {
                Pick::Save(_) => &FileSaveDialog,
                Pick::Folder
                | Pick::Open
                | Pick::PlaylistFile
                | Pick::JsonFiles
                | Pick::AudioFiles => &FileOpenDialog,
            };
            // Before the dialog, so it outlives it.
            let filter_name: HSTRING;
            let dialog: IFileDialog = CoCreateInstance(class, None, CLSCTX_INPROC_SERVER).ok()?;
            let mut options = dialog.GetOptions().ok()? | FOS_FORCEFILESYSTEM;
            if multi {
                options |= FOS_ALLOWMULTISELECT;
            }
            if let Pick::Folder = kind {
                options |= FOS_PICKFOLDERS;
            } else {
                let (name, spec, extension) = filter_for(&kind);
                filter_name = HSTRING::from(name);
                let filter = COMDLG_FILTERSPEC {
                    pszName: PCWSTR(filter_name.as_ptr()),
                    pszSpec: spec,
                };
                dialog.SetFileTypes(&[filter]).ok()?;
                dialog.SetDefaultExtension(extension).ok()?;
            }
            if let Pick::Save(name) = &kind {
                dialog.SetFileName(&HSTRING::from(name.as_str())).ok()?;
            }
            dialog.SetOptions(options).ok()?;
            // Cancelling answers with an error.
            dialog.Show(Some(owner)).ok()?;
            if !multi {
                return item_path(&dialog.GetResult().ok()?).map(|path| vec![path]);
            }
            let results = dialog.cast::<IFileOpenDialog>().ok()?.GetResults().ok()?;
            let count = results.GetCount().ok()?;
            let mut paths = Vec::with_capacity(count as usize);
            for i in 0..count {
                if let Ok(item) = results.GetItemAt(i)
                    && let Some(path) = item_path(&item)
                {
                    paths.push(path);
                }
            }
            Some(paths)
        })()
        .unwrap_or_default();
        CoUninitialize();
        picked
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wide_str(ptr: PCWSTR) -> String {
        // SAFETY: filter_for always hands back static NUL-terminated wide literals
        unsafe { ptr.to_string() }.expect("valid UTF-16 filter literal")
    }

    #[test]
    fn filter_for_handles_playlist_files_and_m3u8_saves() {
        let (name, spec, ext) = filter_for(&Pick::PlaylistFile);
        assert_eq!(name, "Playlist files");
        assert_eq!(wide_str(spec), "*.csv;*.m3u;*.m3u8;*.txt");
        assert_eq!(wide_str(ext), "csv");

        let (name, spec, ext) = filter_for(&Pick::Save("mix.m3u8".into()));
        assert_eq!(name, "M3U8 playlist");
        assert_eq!(wide_str(spec), "*.m3u8");
        assert_eq!(wide_str(ext), "m3u8");

        let (name, spec, ext) = filter_for(&Pick::Save("mix.csv".into()));
        assert_eq!(name, "CSV");
        assert_eq!(wide_str(spec), "*.csv");
        assert_eq!(wide_str(ext), "csv");

        let (name, spec, ext) = filter_for(&Pick::Save("settings.json".into()));
        assert_eq!(name, "JSON");
        assert_eq!(wide_str(spec), "*.json");
        assert_eq!(wide_str(ext), "json");
    }
}
