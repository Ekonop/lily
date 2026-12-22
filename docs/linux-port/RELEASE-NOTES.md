# Lily for Linux

A native YouTube Music client, built from
[Visxoz/lily](https://github.com/Visxoz/lily) for Linux desktops.

## Install

```bash
tar -xzf lily-<version>-linux-x86_64.tar.gz
cd lily-<version>-linux-x86_64
./install-linux.sh
```

The script puts the binary in `~/.local/bin`, the menu entry in
`~/.local/share/applications` and the icon in the hicolor theme, so the app
menu, the window list, notifications and the tray show Lily's own icon.
`./install-linux.sh --prefix DIR` installs elsewhere and
`./install-linux.sh --uninstall` takes it back out.

Start Lily from the app menu rather than a terminal: the desktop gives the
window its app id from the menu entry, and global shortcuts need it.

The `lang` folder holds the translation catalogues.

## What works

Verified on KDE Plasma (Wayland, PipeWire): the window, the home feed, playback,
MPRIS metadata and control, the tray icon, single-instance handover, the XDG
data folder, and the installer.

- Home, Library, search, playlists, albums, artists and history; sign-in with a
  Google or Spotify account in its own window.
- Playback through the desktop's sound server (PipeWire, PulseAudio or ALSA),
  with gapless joins, crossfade, EQ and AutoEq corrections.
- Local music folders, watched with `inotify`.
- **Automix**, including its neural vocal and event models: the download,
  the SHA-256 check and the pure-Rust AVX2+FMA inference all run unchanged.
- The tray (StatusNotifierItem), media keys and panel widgets (**MPRIS**),
  desktop notifications, the file chooser, start-at-sign-in, and one running
  copy per session.
- **Global shortcuts** through the desktop's `GlobalShortcuts` portal: Settings
  holds the keys, the portal owns them, and a press reaches playback.
- Data lives in `$XDG_DATA_HOME/lily` (`~/.local/share/Lily`), and a folder an
  earlier build left in `/tmp` is moved across on start.

New in this build: the installer and its icons, the XDG data folder, and global
shortcuts. The previous build added sign-in, Cast browsing, PO tokens and the
Better Lyrics checks.

## Known limits

- PO tokens and the Better Lyrics Cloudflare check are ported but do not run
  yet on Linux: their hidden WebKitGTK pages fight GTK's single-thread rule
  when two open, and BotGuard's script is blocked by YouTube's Trusted Types
  policy on the embed page. Playback falls back to streams that need no token.
- Keyboard media keys come from the desktop, not from Lily.
- Video export and motion artwork need **FFmpeg** installed:

  ```bash
  sudo apt install ffmpeg        # or: pacman -S ffmpeg, dnf install ffmpeg
  ```

## Build

```bash
scripts/vendor-patched.sh   # the patched crates the build paths to
cargo build --release
```

System packages: `clang cmake ninja-build pkg-config libfontconfig1-dev
libfreetype-dev libgl1-mesa-dev libegl1-mesa-dev libxkbcommon-dev
libwayland-dev libgtk-3-dev libwebkit2gtk-4.1-dev libjavascriptcoregtk-4.1-dev
libsoup-3.0-dev libasound2-dev libssl-dev`.

Lily is free software under the GPL-3.0; see `LICENSE`.
