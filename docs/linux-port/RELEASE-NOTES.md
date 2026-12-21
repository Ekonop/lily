# Lily for Linux

A native YouTube Music client, built from
[Visxoz/lily](https://github.com/Visxoz/lily) for Linux desktops.

## Install

```bash
tar -xzf lily-<version>-linux-x86_64.tar.gz
cd lily-<version>-linux-x86_64
install -Dm755 lily ~/.local/bin/lily
install -Dm644 lily.desktop ~/.local/share/applications/lily.desktop
install -Dm644 io.github.ekonop.Lily.svg ~/.local/share/icons/hicolor/scalable/apps/
update-desktop-database ~/.local/share/applications
```

Keep the `lang` folder beside the binary: it holds the translation
catalogues.

## What works

Verified on KDE Plasma (Wayland, PipeWire): the window, the home feed, playback,
MPRIS metadata and control, the tray icon and single-instance handover.

New in this build: PO tokens are minted in a hidden WebKitGTK page, and the
Better Lyrics Cloudflare check passes in one too, beside the sign-in window
and Cast browsing the previous build added.

- Home, Library, search, playlists, albums, artists and history, signed out
  or — once the sign-in window is ported — signed in.
- Playback through the desktop's sound server (PipeWire, PulseAudio or ALSA),
  with gapless joins, crossfade, EQ and AutoEq corrections.
- Local music folders, watched with `inotify`.
- **Automix**, including its neural vocal and event models: the download,
  the SHA-256 check and the pure-Rust AVX2+FMA inference all run unchanged.
- The tray (StatusNotifierItem), media keys and panel widgets (**MPRIS**),
  desktop notifications, the file chooser, start-at-sign-in, and one running
  copy per session.

## What is not ported yet

Each of these is a phase in [`docs/linux-port/PLAN.md`](docs/linux-port/PLAN.md)
and says so in the app rather than failing quietly:

- Sign-in windows and PO tokens, which need the WebKitGTK page engine.
- Cast browsing.
- PO tokens for Premium streams; playback uses the streams that need none.


Video export and motion artwork need **FFmpeg** installed:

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
