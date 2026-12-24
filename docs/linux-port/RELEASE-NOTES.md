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
menu, the window list, notifications and the tray show Lily's own icon. The
window's Wayland app id and X11 WM_CLASS are `io.github.ekonop.Lily`, the
desktop entry's own name, so KDE shows the icon in the task manager, the
window switcher, the title bar button and pinned launchers.
`./install-linux.sh --prefix DIR` installs elsewhere and
`./install-linux.sh --uninstall` takes it back out.

Start Lily from the app menu rather than a terminal: the desktop gives the
window its app id from the menu entry, and global shortcuts need it.

The `lang` folder holds the translation catalogues.

## What works

Verified on KDE Plasma (Wayland, PipeWire): the window, the home feed,
playback, MPRIS metadata and control, the tray icon, single-instance
handover, the XDG data folder, the installer, global shortcuts and Lossless.

- Home, Library, search, playlists, albums, artists and history; sign-in with a
  Google or Spotify account in its own window.
- Playback through the desktop's sound server (PipeWire, PulseAudio or ALSA),
  with gapless joins, crossfade, EQ and AutoEq corrections, volume levelling,
  reverb, crossfeed, mono, balance and **wide stereo**.
- **Lossless** (Settings ▸ Playback): plays a FLAC copy from Monochrome, a
  third-party service, when it has one, with a consent dialog naming what it
  sees. The session behind it comes from Monochrome's Cloudflare check, run in
  a small window; turning Lossless off deletes it.
- Local music folders, watched with `inotify`.
- **Automix**, including its neural vocal and event models: the download, the
  SHA-256 check and the pure-Rust AVX2+FMA inference all run unchanged.
- The tray (StatusNotifierItem), media keys and panel widgets (**MPRIS**),
  desktop notifications, the file chooser, start-at-sign-in, and one running
  copy per session.
- **Global shortcuts** through the desktop's `GlobalShortcuts` portal: Settings
  holds the keys, the portal owns them, and a press reaches playback.
- PO tokens are minted in a hidden WebKitGTK page on a blank document at the
  YouTube origin (no Trusted Types refusal), so signed-out streams that need
  one resolve without falling back.
- Data lives in `$XDG_DATA_HOME/lily` (`~/.local/share/Lily`), and a folder an
  earlier build left in `/tmp` is moved across on start.

New in this build: Google sign-in now completes on Linux — the cookies are
taken and the sign-in window closes once its page reaches YouTube Music
signed in (a 300 ms poll replaced a callback that only ran on Windows); the
window names its desktop entry (`io.github.ekonop.Lily`)
so every KDE surface shows Lily's icon, and **a local MCP server** so any coding agent can pick and
play songs in the running Lily (see below), on top of Lossless from Monochrome,
wide stereo, and the fixes they brought — one shared GTK thread for every
WebKitGTK page (the check pages and sign-in no longer fight GTK's single-thread
rule), the BotGuard blank page (no Trusted Types refusal), Cloudflare's widget
frames allowed in check pages, and the portal's `Activated` signal matched on
the portal's own path.

### MCP server for agents

`lily --mcp` is a stdio MCP server (protocol 2024-11-05) that talks to the
running app over `$XDG_RUNTIME_DIR/lily-mcp.sock` (mode 0600). Add it to any
agent as a stdio server:

```json
{ "command": "/home/you/.local/bin/lily", "args": ["--mcp"] }
```

Tools: `lily_status`, `lily_search`, `lily_play` (song name, video id or song
link), `lily_queue` (append or play next), `lily_pause`, `lily_resume`,
`lily_next`, `lily_previous`, `lily_seek`, `lily_volume`. Lily must be running
for them to answer.

## Known limits

- **Jam** (listening together) is not reachable yet: its protocol, keys and
  relay session are ported and tested in `src/jam/` (`11` unit tests and a
  live-relay test), but the player sync and the UI screens are not built, and
  upstream ships Jam switched off while testing continues.
- The two hidden WebKitGTK check pages (PO tokens and Cloudflare) and the
  Monochrome challenge window all share one GTK thread; a page that hangs can
  delay the others.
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
