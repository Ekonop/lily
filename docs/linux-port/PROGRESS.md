# Lily Linux port — progress log

Branch: `linux` in `Ekonop/lily` (fork of `Visxoz/lily`) · Plan: [`PLAN.md`](PLAN.md)

Legend: ✅ done · 🟡 in progress · ⬜ not started · ⛔ blocked

| Phase | Status | Note |
|---|---|---|
| 0 — Toolchain, vendoring, baseline | ✅ | bash vendor script; 5 patched crates apply cleanly on Linux |
| 1 — Compile gate | 🟡 | first `cargo check` run collects the Windows-only error surface |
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
