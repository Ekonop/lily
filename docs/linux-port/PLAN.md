# Lily — Linux port: phase-wise implementation plan

Fork: `Ekonop/lily` · Port branch: `linux` · Upstream: `Visxoz/lily` (Windows 10/11, Rust + Slint, ~217k lines across 223 files)

Goal: a first-class Linux build of Lily that keeps **every** feature — full YouTube Music client, local library, Cast, lyrics, Automix **including its neural vocal/event models**, Discord presence, motion artwork — with native Linux implementations of each Windows-only surface instead of stubs.

---

## 0. Ground truth: what is Windows-only today

| Area | Windows mechanism | Files | Lines |
|---|---|---|---|
| Shell / tray | `Shell_NotifyIconW`, Win32 menus, thumbbar (`ITaskbarList3`) | `platform/tray.rs`, `platform/thumbbar.rs`, `platform/jump_list.rs` | ~1.4k |
| Media keys / SMTC | `Windows.Media.SystemMediaTransportControls` | `platform/media_controls.rs` | ~0.6k |
| Global hotkeys | `RegisterHotKey` + message loop | `platform/hotkeys.rs` | ~0.3k |
| Secrets | `CryptProtectData` (DPAPI) | `platform/secret.rs` | 101 |
| Single instance | named mutex + `WM_COPYDATA` | `platform/single_instance.rs` | ~0.2k |
| File dialogs | `IFileOpenDialog` COM | `platform/file_dialog.rs` | ~0.3k |
| Toasts | WinRT `ToastNotification`, `Data_Xml_Dom` | `platform/toast.rs` | ~0.3k |
| Autostart | `HKCU\...\Run` | `platform/autostart.rs` | ~80 |
| Theme / accent / taskbar | `windows-registry`, `DwmGetColorizationColor` | `platform/mod.rs` | ~180 |
| Battery saver / keep awake | `GetSystemPowerStatus`, `SetThreadExecutionState` | `platform/mod.rs` | ~180 |
| Network online / metered | `NotifyNetworkConnectivityHintChange` (IpHelper) | `platform/network.rs` | ~0.4k |
| Google sign-in | WebView2 (`wry`, Edge) + WinRT cookie store | `google_sign_in.rs` | ~0.9k |
| Video decode/encode (motion artwork, lyric video) | Media Foundation `IMFSourceReader`/`IMFSinkWriter` | `motion/video.rs`, `app/now_playing/lyric_video.rs`, `platform/media_foundation.rs` | ~2.2k |
| Japanese readings (romanise) | `LCMapStringEx` (Win32 NLS) | `platform/romanise.rs` | ~0.4k |
| Cast / mDNS sockets | `WSAIoctl`, `GetAdaptersAddresses`, `IP_UNICAST_IF` | `cast/mdns.rs`, `platform/network.rs` | ~0.6k |
| Local file watching | `ReadDirectoryChangesW` | `local/watcher.rs` | ~0.2k |
| Presence IPC | named pipe + `HANDLE` | `presence/ipc.rs` | ~0.3k |
| Data dirs / logs | `%APPDATA%`, `%LOCALAPPDATA%` | `settings/files.rs`, `logger.rs`, `audio_cache.rs` | scattered |
| System language | `GetUserDefaultUILanguage` | `i18n/mod.rs` | scattered |
| CPU fast paths | `AVX2`/`FMA` runtime detect + affinity | `beat_model/{infer,vocals,weights}.rs` | 7.5k (**portable**, keep as-is) |
| Build | `winresource`, `vendor-patched.ps1`, `installer/` | `build.rs`, `scripts/` | — |

Already portable and kept unchanged: `cpal` audio output, `symphonia` decoding, `slint` UI, `reqwest`, `tokio`, `rquickjs` (PO tokens), all API clients, and the whole **Automix neural network** (pure-Rust AVX2+FMA EfficientSED + Open-Unmix with scalar fallback, no ML runtime).

---

## Phase plan

Each phase ends with a verifiable gate. Progress is tracked in [`PROGRESS.md`](PROGRESS.md).

### Phase 0 — Linux toolchain, vendoring, baseline
*Goal: the repo can be prepared and built on Linux at all.*
- Bash port of `scripts/vendor-patched.ps1` (crates patched for Windows reasons must still apply cleanly on Linux).
- `scripts/dev-setup.sh`: system deps (clang, cmake, ninja, pkg-config, fontconfig, glib, webkit2gtk-4.1, libssl, alsa/pulse, pipewire, xkb, wayland/x11 dev), rustup toolchain.
- CI-friendly `cargo check` baseline log to drive Phase 1.
- **Gate:** `vendor/` populated, `cargo check` reaches Lily's own crates and the Windows-only error surface is enumerated.

### Phase 1 — Compile gate (make it a Linux binary)
*Goal: `cargo check` / `cargo build` clean on Linux.*
1. Move `windows`, `windows-sys`, `windows-registry`, `clipboard-win`, `winresource` to `[target.'cfg(windows)'.dependencies]`.
2. Split `src/platform/` into `platform/<area>/mod.rs` + `windows.rs` + `linux.rs` behind `cfg(target_os)`; keep the public `platform::` API identical so call sites do not change.
3. Cross-cutting: `%APPDATA%`→`$XDG_CONFIG_HOME`/`$XDG_DATA_HOME`/`$XDG_CACHE_HOME` via a `paths` helper, log dir, single-instance, system language (`LC_ALL`/`LANG`).
4. Temporarily `cfg`-out the heaviest Windows-only subsystems (Media Foundation video, thumbbar, jump list) behind a `linux_todo` feature so the app builds and runs without them, then bring each back in its own phase.
- **Gate:** `cargo build` produces a runnable `lily` binary on Linux; app window opens with the empty shell.

### Phase 2 — Window, theme, and rendering
- Slint `backend-winit` + Skia: verify Wayland **and** X11 (fallback `SLINT_BACKEND`), client-side decorations vs. KWin/GNOME CSD, custom titlebar drag/resize regions, rounded-corner emulation (DWM corner preference → skip or KWin rule).
- Light/dark + accent: `org.freedesktop.portal.Settings` `color-scheme`/`accent-color` with KDE/GNOME fallbacks.
- HiDPI scaling, fractional scale, monitor/window placement persistence, `keep_screen_on` via `org.freedesktop.ScreenSaver`/`Inhibit`, battery saver via UPower `OnBattery` + power-profiles-daemon.
- **Gate:** window chrome, theme switching, accent color, HiDPI and screen-keep behave on KDE Wayland and GNOME.

### Phase 3 — Audio playback
- cpal on ALSA / PipeWire / PulseAudio: device enumeration + hotplug, default-device following, bit-perfect-ish format negotiation, underruns, exclusive-mode equivalent (PipeWire pro-audio / ALSA `hw:`) behind a setting.
- Restore: `symphonia` decode, gapless splices, seek, normalization, crossfade, EQ/AutoEq, volume ramps.
- **Gate:** a full song and a long playlist play gaplessly on PipeWire with device switching mid-playback.

### Phase 4 — Desktop integrations
- Tray: StatusNotifierItem via `ksni` (works on KDE/most bars) with the existing menu tree.
- Media keys: **MPRIS** (`org.mpris.MediaPlayer2`) — play/pause/next/prev/seek/volume + metadata + artwork, replacing SMTC.
- Global hotkeys: X11 `XGrabKey` fallback + `org.freedesktop.portal.GlobalShortcuts` / KDE KGlobalAccel where available; document Wayland limits.
- Secrets: `org.freedesktop.secrets` (libsecret/kwallet) for OAuth tokens and cookies.
- File dialogs: `org.freedesktop.portal.FileChooser` (with `rfd` fallback).
- Notifications: `org.freedesktop.Notifications` (notify-rust) for the toast surface.
- Autostart: `~/.config/autostart/lily.desktop`; single instance over D-Bus `org.lily.Lily` with raise-file activation.
- Skip with a documented no-op: jump list (`unity` quicklist optional), taskbar thumbbar buttons.
- **Gate:** every sidebar/menu action reachable, media keys control playback, tray survives Plasma restart, secrets persist encrypted.

### Phase 5 — Google sign-in (no WebView2 on Linux)
- `wry` with the `webkit2gtk-4.1` backend, isolated data dir, cookie import/export through `webkit2gtk` cookie manager, then hand off to the existing token flow.
- Fallback: system-browser OAuth with loopback redirect for systems whose WebKitGTK lacks required features.
- **Gate:** sign in to two Google accounts, switch brand channels, tokens encrypted at rest, sign-out purges cookies.

### Phase 6 — Automix neural network (feature-complete)
- Keep `beat_model/{infer,vocals,weights}.rs` math untouched; port only the platform seams: CPU feature detect (x86_64 AVX2/FMA **and** aarch64 NEON scalar path), thread affinity/naming, memory trimming, idle eviction timers.
- Model download/verify (SHA-256 + byte count) into XDG data dir; AVX2-dispatched kernels validated against the scalar reference on Linux; add a `--self-test` automix case.
- Power-aware skipping (battery saver), cancellation between LSTM steps, two-pass fusion in `audio/engine/vocal_spectrum.rs`.
- **Gate:** download the three models, run inference on the same tracks and compare cue boundaries bit-for-bit against a Windows reference run (recorded fixtures).

### Phase 7 — Media, motion artwork, and video
- Replace Media Foundation with an ffmpeg-based decode/encode backend (`ffmpeg`/`ffprobe` child processes) for motion artwork and lyric video, keeping the existing timeline/render code and swapping only the codec seam; graceful degradation when ffmpeg is absent.
- **Gate:** a Spotify/Apple motion clip renders and a lyric video exports an MP4 on Linux, matching Windows output within tolerance.

### Phase 8 — Network, Cast, presence, local library
- Connectivity/online + metered detection via NetworkManager D-Bus (with netlink fallback); adapter enumeration via `getifaddrs`.
- Cast/mDNS: replace `WSAIoctl`/`IP_UNICAST_IF` with Linux `IP_UNICAST_IF`/`SO_BINDTODEVICE`, IPv4/IPv6 multicast on all interfaces.
- Local library watcher on `inotify`; presence IPC over a Unix socket; Discord presence unchanged.
- Language detection, romanisation (Japanese readings) via `kakasi`/`icu` equivalents, translations unchanged.
- **Gate:** local folder scan, cast to a Chromecast, Discord presence, and lyric romanisation all work.

### Phase 9 — Packaging, CI, and parity sign-off
- `.desktop` entry, scalable icons from `icons/`, AppImage + `.deb` + Flatpak manifests, `lily --self-test` in CI, GitHub Actions matrix (windows + linux) so upstream stays mergeable, README/docs Linux section.
- **Gate:** fresh Ubuntu 24.04 + Fedora + Arch install runs from package; CI green on both OSes.

---

## Working rules
- Upstream stays a clean remote; every commit on `linux` is a reviewable, self-contained step that keeps Windows building.
- No stubs left behind: a feature is either ported, or explicitly gated with a user-visible note and tracked in PROGRESS.md.
- Anything measured (latency, memory, cue accuracy, render parity) is recorded in PROGRESS.md with the command used.
