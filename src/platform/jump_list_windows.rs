//! The taskbar's jump list: Search, Downloads, Play and two quick plays, each launching the
//! exe with its argument, which a running copy is handed (`launch`).

use std::{
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use windows::{
    Win32::{
        Foundation::PROPERTYKEY,
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
            CoCreateInstance, CoInitializeEx, CoUninitialize, StructuredStorage::PROPVARIANT,
        },
        UI::Shell::{
            Common::{IObjectArray, IObjectCollection},
            DestinationList, EnumerableObjectCollection, ICustomDestinationList, IShellLinkW,
            PropertiesSystem::IPropertyStore,
            ShellLink,
        },
    },
    core::{GUID, HSTRING, Interface, Result},
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

use crate::i18n::tr_noop;

pub const UPDATE_ARG: &str = "--update-jump-list";
pub const STAMP: &str = "jump-list.stamp";

/// A task's name, which it shows only with; not in the feature this crate builds.
const TITLE: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xf29f85e0_4ff9_1068_ab91_08002b27b3d9),
    pid: 2,
};
/// Named in English, shown through `i18n::text`.
const TASKS: [(&str, &str); 5] = [
    (tr_noop!("Search"), "--search"),
    (tr_noop!("Downloads"), "--downloads"),
    (tr_noop!("Play"), "--play"),
    (tr_noop!("Liked music"), "--liked"),
    (tr_noop!("Shuffle downloads"), "--shuffle-downloads"),
];

fn stamp_path() -> PathBuf {
    crate::settings::data_dir().join(STAMP)
}

fn stamp_contents(exe: &Path, language: &str, version: &str) -> String {
    format!("{}\n{language}\n{version}\n", exe.display())
}

fn stamp_matches(path: &Path, expected: &str) -> bool {
    std::fs::read_to_string(path).ok().as_deref() == Some(expected)
}

// Spawns a detached helper only when the exe path, language, or version changed.
pub fn ensure_updated() {
    if cfg!(debug_assertions) {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let expected = stamp_contents(&exe, crate::i18n::code(), env!("CARGO_PKG_VERSION"));
    if stamp_matches(&stamp_path(), &expected) {
        return;
    }
    let spawned = Command::new(&exe)
        .arg(UPDATE_ARG)
        .arg(crate::settings::data_dir())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
    if let Err(e) = spawned {
        log::warn!("could not start the jump list helper: {e}");
    }
}

// Writes the taskbar jump list in the short-lived helper process and saves the stamp.
pub fn write_now() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    if let Err(e) = build(&exe) {
        log::warn!("could not set the jump list: {e}");
        return;
    }
    let stamp = stamp_contents(&exe, crate::i18n::code(), env!("CARGO_PKG_VERSION"));
    if let Err(e) = crate::settings::write_atomic(&stamp_path(), stamp.as_bytes()) {
        log::warn!("could not save the jump list stamp: {e}");
    }
}

fn build(exe: &Path) -> Result<()> {
    let exe = HSTRING::from(exe);
    // SAFETY: COM is up on this thread for every call, and each object made
    // is released before it shuts down; the strings outlive the calls.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).ok()?;
        let built = (|| {
            let list: ICustomDestinationList =
                CoCreateInstance(&DestinationList, None, CLSCTX_INPROC_SERVER)?;
            let mut slots = 0;
            // Tasks only, so what the user removed asks nothing of them.
            let _removed: IObjectArray = list.BeginList(&mut slots)?;
            let tasks: IObjectCollection =
                CoCreateInstance(&EnumerableObjectCollection, None, CLSCTX_INPROC_SERVER)?;
            for (title, argument) in TASKS {
                let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
                link.SetPath(&exe)?;
                link.SetArguments(&HSTRING::from(argument))?;
                link.SetIconLocation(&exe, 0)?;
                let properties: IPropertyStore = link.cast()?;
                properties.SetValue(&TITLE, &PROPVARIANT::from(crate::i18n::text(title)))?;
                properties.Commit()?;
                tasks.AddObject(&link)?;
            }
            list.AddUserTasks(&tasks.cast::<IObjectArray>()?)?;
            list.CommitList()
        })();
        CoUninitialize();
        built
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamp_matches_only_when_exe_language_and_version_agree() {
        let dir = std::env::temp_dir().join(format!("lily-jl-stamp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("jump-list.stamp");
        let exe = Path::new(r"C:\Program Files\Lily\lily.exe");
        let current = stamp_contents(exe, "en", "0.2.1");
        assert!(!stamp_matches(&file, &current));
        crate::settings::write_atomic(&file, current.as_bytes()).unwrap();
        assert!(stamp_matches(&file, &current));
        assert!(!stamp_matches(&file, &stamp_contents(exe, "ja", "0.2.1")));
        assert!(!stamp_matches(&file, &stamp_contents(exe, "en", "0.2.2")));
        assert!(!stamp_matches(
            &file,
            &stamp_contents(Path::new(r"D:\Lily\lily.exe"), "en", "0.2.1"),
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
