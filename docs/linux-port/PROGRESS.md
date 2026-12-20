# Lily Linux port — progress log

Branch: `linux` in `Ekonop/lily` (fork of `Visxoz/lily`) · Plan: [`PLAN.md`](PLAN.md)

Legend: ✅ done · 🟡 in progress · ⬜ not started · ⛔ blocked

| Phase | Status | Note |
|---|---|---|
| 0 — Toolchain, vendoring, baseline | ✅ | bash vendor script; 5 patched crates apply cleanly on Linux |
| 1 — Compile gate | 🟡 | build config done; 128 errors left in Lily's own crate (list below) |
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
