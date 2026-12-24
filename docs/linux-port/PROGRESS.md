# Lily Linux port — progress log

Branch: `linux` in `Ekonop/lily` (fork of `Visxoz/lily`) · Plan: [`PLAN.md`](PLAN.md)

Legend: ✅ done · 🟡 in progress · ⬜ not started · ⛔ blocked

| Phase | Status | Note |
|---|---|---|
| 0 — Toolchain, vendoring, baseline | ✅ | bash vendor script; 5 patched crates apply cleanly on Linux |
| 1 — Compile gate | ✅ | `cargo check --all-targets` is clean on Linux; the binary comes from CI |
| 2 — Window, theme, rendering | ⬜ | |
| 3 — Audio playback | ⬜ | cpal/symphonia already portable |
| 4 — Desktop integrations | ⬜ | tray / MPRIS / hotkeys / secrets / portals |
| 5 — Google sign-in | ⬜ | WebView2 → WebKitGTK |
| 6 — Automix neural network | ⬜ | pure-Rust models kept as-is; platform seams only |
| 7 — Motion artwork & video | ⬜ | Media Foundation → ffmpeg |
| 8 — Network, Cast, presence, local | ⬜ | |
| 9 — Packaging, CI, parity sign-off | ⬜ | |

---

## Log

### 2026-12-20 — Phase 0 complete

- Forked upstream to `Ekonop/lily`, cloned to `/home/vansh/Projects/lily` with `upstream` + `origin` remotes, branch `linux` created.
- Inventoried the Windows-only surface (see PLAN.md §0): 14 modules under `src/platform/`, plus Media Foundation video, WebView2 sign-in, Win32 romanisation, IpHelper connectivity, and `%APPDATA%` paths.
- Confirmed the **Automix neural network is already platform-independent**: `src/beat_model/{infer,vocals,weights}.rs` (7,586 lines) is pure Rust (EfficientSED FMN10 + Open-Unmix HQ, AVX2+FMA with scalar fallback), models fetched from the pinned `models-v1` release. Only CPU-detect/affinity/power seams are Windows-specific.
- Wrote `scripts/vendor-patched.sh`, a bash port of `scripts/vendor-patched.ps1`:
  - resolves versions from `Cargo.lock`, downloads `.crate` from `static.crates.io`, verifies the crates.io index SHA-256, strips packaging files, applies `patches/<crate>.patch`, installs to `vendor/`, and copies the patch beside it (so `build.rs`'s staleness check passes).
  - **Verified:** all five patched crates vendor and apply cleanly on Linux —
    `i-slint-common 1.19.1`, `i-slint-core 1.19.1`, `i-slint-backend-winit 1.19.1`, `i-slint-renderer-skia 1.19.1`, `symphonia-format-mkv 0.6.1`.
- Toolchain on this machine: `rustc 1.99.0` / `cargo 1.99.0` (edition 2024 fine).
- Started the first `cargo check` on Linux to capture the compile-error surface for Phase 1.

### 2026-12-20 — Phase 1a complete: build configuration is Linux-clean

`cargo check` now compiles the whole dependency graph on Linux and reaches Lily's
own crate. Three real blockers were fixed:

1. **`wry` had no Linux backend.** Lily built it with `default-features = false`
   and no feature, which only works on Windows. Linux needs `linux-body`
   (WebKitGTK + `gtk` + `soup3` + `javascriptcore-rs`); that is now the
   non-Windows dependency.
2. **The vendored Skia renderer had no Vulkan factory.** `patches/i-slint-renderer-skia.patch`
   deletes `default_vulkan`/`default_metal` (the port only needs D3D12 and
   OpenGL), but `i-slint-backend-winit` still called `default_vulkan` on Unix
   because `supports_vulkan` was set for every non-Apple Unix. The winit patch
   now derives `supports_vulkan` from the `renderer-skia-vulkan` feature alone,
   so the deleted factory is never referenced.
3. **Slint renderer selection is per target.** Windows keeps
   `renderer-skia` (native D3D12); everything else uses `renderer-skia-opengl`,
   which works on both X11 and Wayland. `slint` therefore moved out of
   `[dependencies]` into both target tables.

Also: `build.rs` no longer runs `winresource` off Windows, and `arboard` is the
non-Windows clipboard.

## Phase 1b work list (from `phase1-error-surface.log`, 128 errors, 41 files)

Grouped by what has to happen, largest first:

| # | Area | Files | Errors | Work |
|---|---|---|---|---|
| 1 | Global hotkeys | `platform/hotkeys.rs` | 40 | Split: keep `Command`/`Hotkey`/`Hotkeys` key-value model (portable) in `hotkeys.rs`; move `RegisterHotKey` path to `hotkeys_windows.rs`; add `hotkeys_linux.rs` (X11 `XGrabKey` + `org.freedesktop.portal.GlobalShortcuts`), capture from Slint key events instead of `WM_KEYDOWN` |
| 2 | WebView2 in PO tokens | `streams/po_token.rs` | 8 | `with_browser_accelerator`/`additional_browser_args`/`environment` are Win32-only; on WebKitGTK set a fixed UA + `WEBKIT_DISABLE_*` env instead |
| 3 | Cast mDNS sockets | `cast/mdns.rs` | 8 | `as_raw_socket` → `AsRawFd`; `WSAENETRESET`/`WSAENETDOWN` → `ENETRESET`/`ENETDOWN`; `IP_UNICAST_IF` semantics on Linux |
| 4 | Media Foundation video | `motion/video.rs`, `app/now_playing/lyric_video.rs`, `platform/media_foundation.rs` | 13 | Gate behind `cfg(windows)`; Linux gets the ffmpeg child-process backend (Phase 7) and a `None` return until then |
| 5 | Window/platform free functions | `platform/mod.rs` | 5 | Rewrite as `desktop_windows.rs` + `desktop_linux.rs` (xdg-open, XDG theme, `/sys` battery, `malloc_trim`, `systemd-inhibit`) |
| 6 | Entry point & window attrs | `main.rs`, `app/window.rs`, `app/now_playing/mini.rs`, `app/playback/soak.rs` | 10 | `Icon::from_resource`, `with_taskbar_icon`, `with_skip_taskbar`, `with_drag_and_drop`, `SetThreadExecutionState`, window-class plumbing |
| 7 | Positional file I/O | `audio/source/mod.rs`, `audio/source/download.rs`, `beat_model/weights.rs`, `settings/files.rs`, `local/mod.rs`, `local/watcher.rs` | 20 | New `platform/file_io.rs` (`read_at`/`write_at` shim), metadata flag helpers, `inotify` watcher |
| 8 | Language / region / romanisation | `i18n/mod.rs`, `api/lyrics/{translate,matching}.rs`, `api/convert.rs`, `motion/apple.rs`, `platform/romanise.rs` | 11 | `$LANG`/`$LC_*` parsing, no `LCMapString` (use ICU or skip folding), GeoName → country from locale |
| 9 | Secret / single instance / tray / MPRIS / toasts / dialogs / autostart / jump list / thumbbar | 10 platform modules | 12 | Each becomes `x.rs` (facade) + `x_windows.rs` + `x_linux.rs`; Linux bodies as in PLAN.md Phase 4 |
| 10 | Clipboard | `app/browse/actions.rs`, `app/dialogs.rs`, `app/now_playing/lyric_card.rs`, `app/self_test.rs` | 7 | New `platform/clipboard.rs` (`set_text`, `set_image_png`) over `arboard` / `clipboard-win` |
| 11 | Automix CPU seams | `beat_model/infer.rs` | 2 | `is_x86_feature_detected!` instead of `GetLogicalProcessorInformationEx`; `sched_setscheduler`/`nice` for the inference thread |
| 12 | Presence IPC, logging, Google sign-in | `presence/ipc.rs`, `logger.rs`, `google_sign_in.rs`, `self_test.rs` | 8 | Unix socket instead of named pipe, XDG log dir, WebKitGTK sign-in window |

Ground rule for 1b: `platform/<area>.rs` becomes a facade (`#[cfg(windows)] #[path = "<area>_windows.rs"] mod imp;` + the Linux equivalent), so every existing call site
(`platform::tray::Tray`, `platform::hotkeys::register`, …) keeps the same path and
signature. Nothing in `app/` should need to change for a platform swap.

### How to resume

```bash
cd ~/Projects/lily && git checkout linux
scripts/vendor-patched.sh            # only after changing patches/
cargo check --message-format short   # ~3 min warm, deps already built
```

### Build policy: binaries from CI, verification locally

A full debug build on this machine takes over half an hour (WebKitGTK, Skia
and GTK are all built from source), so **binaries are built by GitHub
Actions** and everything else is checked locally, where an incremental
`cargo check` takes a few seconds:

```bash
scripts/vendor-patched.sh           # only after changing patches/
cargo check --all-targets           # whole crate, tests included
cargo test --lib --no-default-features 2>/dev/null || cargo test --lib  # unit tests
```

`.github/workflows/linux.yml` is the only pipeline in this fork: it builds,
tests, packages a tarball (`lily-<version>-linux-x86_64.tar.gz`) with the
binary, the `.desktop` file, the icon and `lang/`, and — on a `v*` tag —
publishes that tarball as the release. The Windows and iOS pipelines were
removed on this fork: it ships Linux only.

### 2026-12-20 — Phase 1b complete: the crate compiles on Linux

The whole crate, tests included, now type-checks and builds on Linux. Every
Windows-only surface is either ported (see the commit "port: compile Lily on
Linux") or, where the desktop has no equivalent yet, replaced by a Linux
implementation that keeps the same module path and public items:

| Area | Linux implementation |
|---|---|
| Encrypted sign-in data | XChaCha20-Poly1305 under a 0600 key in the data folder |
| Single instance | Unix socket in `XDG_RUNTIME_DIR`, hands a second launch's arguments over |
| Start at sign-in | `~/.config/autostart/lily.desktop` |
| Tray | StatusNotifierItem via `ksni`, actions posted to the UI thread on a timer |
| Media keys / panel widget | MPRIS (`org.mpris.MediaPlayer2` + `.Player`) over `zbus` |
| Global hotkeys | Keysym model and in-window capture; registration refused with a log line (Wayland has no grab without a portal) |
| File chooser | `kdialog` / `zenity` |
| Toasts | `notify-send` |
| Tray thumb buttons, jump list | No-ops (no panel equivalent) |
| Appearance, accent, links, battery, screen-on, heap | XDG portal / `kdeglobals` / GTK `settings.ini`, `xdg-open`, `/sys/class/power_supply`, `systemd-inhibit`, `malloc_trim` |
| Language and region | `LC_*` / `LANG` tags; English names for content languages and regions |
| Positional file I/O, spill files, hidden/cloud flags | `read_at`/`write_at`, unlink-on-open, dot-file hiding |
| Clipboard | `arboard` |
| Sort keys | Folding in Rust (case, accents, widths) instead of `LCMapString` |
| CPU topology, thread priority | `/sys/devices/system/cpu/*/topology`, `setpriority` |
| Folder watching | `inotify` with a settle window and a retry for sleeping shares |
| Discord presence | Unix socket `discord-ipc-*` |
| Offline / metered | `/proc/net/route`, `/proc/net/ipv6_route`, `nmcli` |
| Memory in the soak test | `/proc/self/status` |
| Motion artwork | FFmpeg decode to RGBA frames |
| Window state | winit visibility and focus (no occlusion or cloak reporting) |

Still gated off, each its own phase, each saying so in the app:

| Feature | Phase | Why it waits |
|---|---|---|
| Lyric-card video export | 7 | Needs an encoder; FFmpeg is the plan |
| Cast browsing | 8 | Adapter enumeration and `IP_UNICAST_IF` need a Linux mDNS browser |
| PO tokens | 5 | Needs the WebKitGTK page engine first |
| Google / Spotify sign-in | 5 | Same WebKitGTK window |

### 2026-12-21 — the binary runs on Linux, verified on a real desktop

CI build #5 (`758187c`, 27m15s) is green: build, 1679 tests, package, upload.
The tarball was downloaded, its SHA-256 checked, and run on this machine
(KDE Plasma, Wayland + PipeWire):

| Check | Result |
|---|---|
| Window opens and draws | ✅ FemtoVG over OpenGL |
| Home feed from YouTube Music | ✅ trending and new releases loaded |
| Playback | ✅ `pactl` shows a `PipeWire ALSA [lily]` sink-input |
| Now playing | ✅ 0:34 / 3:34, OPUS 137 |
| MPRIS | ✅ `org.mpris.MediaPlayer2.lily` on the bus, metadata and art URL correct |
| MPRIS control | ✅ `Pause` → "Paused", `Play` → "Playing" |
| Tray | ✅ `org.kde.StatusNotifierItem-547458-1` registered with the Plasma watcher |
| Single instance | ✅ a second `lily --play …` exited and handed the song over |
| Log | ✅ one line, "Lily 0.2.2 started"; no errors, no panics |

Two things this run caught that the test suite could not:

1. **The vendored Skia renderer has no Linux surface.** The Windows patch keeps
   only Direct3D 12, so the window refused to open with "Only the native
   Direct3D 12 Skia surface is enabled in this build". Off Windows the window is
   now drawn by **FemtoVG** over OpenGL, Slint's own Linux renderer. Skia is no
   longer in the Linux dependency tree, which also shortens the build.
2. **FFmpeg needed three fixes**: `-nostdin` made it ignore the frame pipe, its
   stderr was being discarded (so a failed export said nothing useful), and CI
   did not install it. All three are fixed and the encode test exercises the
   real binary.

### What is left

Phases 5, 7 and 8 of the plan: the WebKitGTK page engine (Google/Spotify
sign-in windows and PO tokens), Cast browsing, and the portal-based global
shortcuts. Everything else is ported and, where it could be, verified on a
running app.

### 2026-12-21 — sign-in and Cast browsing ported

- **Sign-in** (`google_sign_in.rs`): wry hosts a Linux page in a GTK
  container, and GTK lives on one thread, so the page now gets a window, a
  webview and a toolkit loop of its own; the app asks it for its address and
  cookies over a channel and reads the same `PageState` the Windows child
  view produces. Both session checks (Google's cookie header, Spotify's
  `sp_dc`) read that record, `SignIn::present()` raises whichever window
  holds the page, and a page closed from the desktop runs the app's own close
  path through the Slint window's `CloseRequested`.
- **Cast browsing** (`cast/mdns_linux.rs`): binds the shared 5353 port, joins
  the multicast group on each IPv4 interface, asks
  `_googlecast._tcp.local` for PTR/SRV/TXT/A records and folds them into
  `CastDevice`s that expire after two minutes of silence. The name reader
  (compression pointers included), the record fold and the device assembly
  have tests, and all five were run standalone against the module's own code.

- **PO tokens** (`streams/po_token.rs`): the Windows offscreen WebView2 host
  moved behind `cfg(windows)`, and a WebKitGTK host took its place — a hidden
  GTK window on its own thread, the embed page for the YouTube origin, the
  same IPC protocol, caches, challenge fetch and JavaScript steps. The
  challenge host page is `CHALLENGE_URL` (the embed) rather than a blank
  custom-scheme document, because wry cannot override `https` on Linux.
- **Lyrics pass** (`lyrics_pass.rs`): the Turnstile page is a hidden GTK
  window of its own; its answer arrives on the page's thread and is collected
  on the UI thread by a timer.

### Released

- `v0.2.2-linux.1` — first Linux build (FemtoVG, PipeWire, MPRIS, tray, single instance).
- `v0.2.2-linux.2` — sign-in window, Cast browsing over mDNS.
- `v0.2.2-linux.3` — PO tokens and the Better Lyrics Cloudflare check in hidden
  WebKitGTK pages (CI: 1700 tests green, tarball 23.9 MB).

### Global shortcuts on Linux

- `platform/portal_shortcuts_linux.rs` holds a session on
  `org.freedesktop.portal.GlobalShortcuts` (one per process), binds the
  configured set with `BindShortcuts`, and turns `Activated` signals back into
  tray actions. A desktop without the portal is detected once and reported.
- `platform/hotkeys_linux.rs` maps keysyms to the portal's trigger names
  (`CTRL+ALT+p`, `LOGO+F5`).
- Capture is fed from the window: `SettingsExtras.feed-hotkey` +
  `AppWindow.focus-keys()`, since Linux has no hidden window to hook.
- The portal needs an app id: it works when Lily is started from its desktop
  entry (`io.github.ekonop.Lily.desktop`, systemd scope
  `app-io.github.ekonop.Lily-<pid>.scope`), and a launch from a terminal is
  refused with that said in the log.
- Data folder: settings and caches were landing in the temp directory off
  Windows (`APPDATA` is Windows-only); they now live under
  `$XDG_DATA_HOME`/`~/.local/share`, and a folder left in the temp directory
  is moved across on start.

### Lossless (Monochrome)

- Settings > Playback > Lossless (with a consent dialog naming Monochrome as
  a third party not vetted by Lily): `set_lossless` saves the setting and
  turns `streams::monochrome` on or off; off deletes the stored session.
- The session comes from Monochrome's Cloudflare challenge
  (`https://monochrome.st/challenge`) run in a small window on the shared GTK
  thread. The page only talks to an embedder through `window.parent`, so an
  injected shim parent catches its `done` token. A hidden page cannot be
  tapped, hence the visible window; closing it ends the check at once.
- `src/streams/monochrome.rs` ports `Monochrome.swift`: catalogue search and
  matching (title, artist, length ±3 s, explicit rule), signed link held to
  https and a 3 h expiry, a 42-byte range probe that parses FLAC STREAMINFO
  and checks the file length fits it, and public-address-only resolution.
  Sessions are kept encrypted (`monochrome-session.bin`), renewed an hour
  before lapsing, backed off after refusals.
- Playback resolves lossless beside YouTube and swaps the stream when found;
  the engine accepts the probed host (`monochrome::allows_host`), plays FLAC
  (bit depth shown in Stats for nerds) and refreshes to YouTube if it breaks
  off partway. Verified live on KDE: check passed, session stored, FLAC
  played (`playing audio/flac at 44100 Hz, 2 ch`).
- Note: wry's GTK navigation handler runs for every frame, not just the top
  one, so a check page must allow `challenges.cloudflare.com` beside its own
  host or Turnstile's iframe is denied and the page stays blank.

### Jam (in progress)

Ported so far, with tests (12 passing): `src/jam/{invite, crypto, frame,
message, clock, host, outbox}` — the invite code (base64url of version +
16-byte secret + host public key, room = SHA-256 prefix, link and paste
detection), the X25519 + HKDF-SHA256 + ChaCha20-Poly1305 channel with the
nonce replay window, the relay's frames and commands, the protobuf messages
(roster/queue/state/refused/knock/request), clock estimation and rate-limit
buckets, the host's knock/approve/online accounting, and the outbox that
keeps the latest state per guest.

Since then: `src/jam/transport.rs` (WebSocket with the `lily-jam.1`
subprotocol) and `src/jam/session.rs` (the host/guest loop: open or knock,
welcome/wait, knock approval, joined/away/left, sealed messages both ways,
host-away/host-back, ping, relay clock, reconnect with backoff). Verified
against the live relay `jam.visx.red` by an ignored test
(`jam::session::tests::hosts_and_guests_meet_through_the_relay`): host
opens, guest knocks, host approves, both join, the host's sealed roster and
state reach the guest, and the guest's sealed request reaches the host.

Still to build for Jam (not in this build): the player sync (host publishes
queue and state, guests follow and send requests) and the Slint UI (Jam
sheet, room view, invite share, QR), behind a settings switch since iOS
ships Jam disabled (`enabled = false`). The `src/jam` modules are compiled
with `#[allow(dead_code)]` until then.

### Local MCP server

- `src/mcp.rs`: `lily --mcp` speaks MCP over stdio (initialize, ping,
  tools/list, tools/call) and forwards each call to the running app over a
  Unix socket at `$XDG_RUNTIME_DIR/lily-mcp.sock` (0600). The app listens on
  its Tokio runtime and answers on the UI thread via a Slint timer
  (`src/app/mcp.rs`), so tools act on the live player and queue.
- Tools: `lily_status`, `lily_search`, `lily_play`, `lily_queue`, `lily_pause`,
  `lily_resume`, `lily_next`, `lily_previous`, `lily_seek`, `lily_volume`.
- Verified against a running build: initialize/tools/list answered,
  `lily_status` reported the playing track and queue, `lily_search` returned
  matches, `lily_play` started a song (log: `playing audio/webm`),
  `lily_queue` added the next song, and pause/resume/volume answered.

### App icon across KDE

- The hicolor icon (`io.github.ekonop.Lily.svg`) and the desktop entry cover
  the app menu, KRunner, pinned launchers, System Settings and MPRIS/e.g.
  notifications; the tray draws its own pixmaps and names the same icon.
- The window's Wayland app id (`xdg_toplevel.set_app_id`) and X11 WM_CLASS are
  now `io.github.ekonop.Lily` (via winit's `WindowAttributesExtWayland` and
  `WindowAttributesExtX11`), matching the desktop entry's file name and its
  `StartupWMClass`, so KDE's task manager, window switcher, title bar and
  rules find the icon. Verified with `WAYLAND_DEBUG=1`: the client sends
  `set_app_id("io.github.ekonop.Lily")`.
- The PulseAudio/PipeWire stream icon (Audio Volume applet) comes from the
  stream's `application.icon_name` property, which cpal doesn't let the app
  set; that one place keeps the generic audio icon.

### Sign-in completion on Linux (fixed 2026-12-24)

- The GTK sign-in page's load callback only raised a flag (`loaded`), and the
  session was read by a UI-thread check that only ran from that callback on
  Windows. On Linux nothing polled after the window opened, so the page
  reached YouTube Music signed in and the window stayed open with the dialog
  spinning. Now, once the page is attached, a 300 ms UI timer asks the page
  for its session while the window is open; when the URL is on YouTube Music
  and holds `SAPISID`/`__Secure-3PAPISID`, the cookies are taken and the
  window closes. Re-attaching no longer calls `present()`, so the poll does
  not raise the window every tick.

### Building while porting

The bin crate is large and a `dev` build it takes ~15 min (~4 min for a
`cargo check`). Two shortcuts, both verified here:

- Type-check with `cargo check --all-targets` (seconds to a minute).
- Run with `cargo build --profile ci --bin lily` — no debug info, no
  optimisation: ~58 s to rebuild after a change, its deps ~6 min once. Use
  the `dev` profile (or a CI release artifact) only when audio or rendering
  speed matters.
- Test with `cargo test --profile ci --bin lily <filter>` or, for new pure
  logic, in a small workspace crate so the test builds in seconds.

### Fixed at runtime (2026-12-22/23)

- **PO tokens / Cloudflare check**: their hidden WebKitGTK pages each called
  `gtk::init` on a thread of their own, and GTK refuses a second thread
  (`Attempted to initialize GTK from two different threads`). Fixed with one
  shared GTK thread (`src/platform/gtk_host.rs`) for every WebKitGTK page
  (BotGuard, the Cloudflare checks and sign-in). BotGuard also hit YouTube's
  Trusted Types CSP (`Refused to evaluate a string as JavaScript`) on the
  embed page; the Linux host now loads Lily's own blank document at the
  YouTube origin (`load_html(.., Some(ORIGIN))`), so eval is allowed and the
  origin is what the script checks. Verified: `BotGuard ready in 3364 ms,
  minting for 43200 s` and a resolved token stream. The Monochrome Cloudflare
  check passed and stored its session.
- **Check pages and Cloudflare's frames**: wry's GTK navigation handler sees
  every frame, not only the top one, so a check page must allow
  `challenges.cloudflare.com` beside its own host or Turnstile's iframe is
  denied and the page stays blank.
- **Global shortcuts**: twice fixed against the desktop. `BindShortcuts`
  takes the session as an object path, and the portal's `Activated` signal
  has the portal's own path as its message path (the session is argument 0),
  so the match rule must not filter on the session path. Binding verified
  live (KWin holds `cmd0=Ctrl+Alt+P`).

### What remains

Nothing from the Windows feature set is left unported. Jam's protocol and
relay session are ported and tested but not wired to the player or the UI
(see above), and iOS itself ships Jam disabled. Known limits, all stated
where they bite rather than hidden: the portal needs an app id (start Lily
from its desktop entry for hotkeys), and a desktop without the
GlobalShortcuts portal refuses shortcuts with a Settings note.
