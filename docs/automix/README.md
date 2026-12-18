# Automix vocal detection

Lily reads decoded intros and endings locally on Windows using pure-Rust AVX2+FMA CPU inference (with a scalar fallback) and zero external ML runtime dependencies. Both vocal models read the FP16 weight blobs directly in Rust, while Beat This! supplies beats and downbeats independently. Cached analyses and timed lyrics are reused automatically across plays.

## Installation

In **Settings ▸ Playback**, enable Automix and choose **Automix models → Download**. A fresh install downloads 41.11 MB (`lily-beat-v1.bin`, `LilyVocals-umxhq-fp16-v1.weight.bin`, and `LilyEvents-fmn10-fp16-v1.weight.bin`). For an existing Beat This! installation, **Update** downloads only the two missing vocal models (20.23 MB). **Remove** deletes the downloaded models folder atomically after retiring active model handles. Without the download, Lily still plans blends from onsets, harmonic tone, and timed lyrics.

All three models download from [Visxoz/lily models-v1](https://github.com/Visxoz/lily/releases/tag/models-v1). Only that pinned HTTPS release prefix (and a single redirect hop to `release-assets.githubusercontent.com`) is permitted by `src/http.rs`.

## Checkpoints

| Download | Upstream checkpoint | Source SHA-256 |
| --- | --- | --- |
| LilyEvents | [EfficientSED v0.0.1, fmn10_strong.pt](https://github.com/theMoro/EfficientSED/releases/tag/v0.0.1) | `92a5c1dc5aa21620e262420c4cc657d2f699bdfa20a748de506c354a2fe2770a` |
| LilyVocals | [Open-Unmix HQ, vocals-b62c91ce.pth](https://zenodo.org/records/3370489) | `b62c91cedbc7a066f1778ead5b5cecb377aa3a46a31af1cce7c5c8769339d083` |

The [EfficientSED repository licence](https://github.com/theMoro/EfficientSED/blob/v0.0.1/LICENSE) is MIT. The Open-Unmix HQ record lists MIT for the weights. The [EfficientSED](LilyEvents-LICENSE.txt) and [Open-Unmix](LilyVocals-LICENSE.txt) notices accompany the release.

The [installer](../../src/beat_model/mod.rs) verifies the exact byte count and SHA-256 of each file while streaming to a staged temporary file, then renames each completed model atomically into `%APPDATA%\Lily\models`. After cancellation or a failure, any already-committed models remain usable. No model weights ship in the installer.

## Signal path

- **LilyEvents** runs the [EfficientSED FMN10](https://github.com/theMoro/EfficientSED/tree/e3449bfd1f4922b81d82410ed842653f462bfca8) architecture in pure Rust (`src/beat_model/vocals.rs`) over ten-second 16 kHz mono blocks: 128 Kaldi log-mel bands at 100 frames per second (`512`-sample FFT, `400`-sample symmetric Hann window, `0.97` pre-emphasis, `0.2 * ln(max(mel, 1e-7)) + 0.9`). The 8-class singing head takes the maximum logit across child singing, choir, female singing, male singing, rapping, singing, synthetic singing, and yodelling, followed by sigmoid at 25 Hz.
- **LilyVocals** runs [Open-Unmix HQ](https://zenodo.org/records/3370489) in pure Rust (`src/beat_model/vocals.rs`) over up to 30 seconds at 44.1 kHz (`4,096`-sample periodic Hann window, `1,024`-sample hop, magnitude bins `0..1,487` per channel). It executes the 3-layer bidirectional LSTM (`[i, f, o, z]` gate layout) and folded batch-normalised linear layers, then computes the square root of the vocal-to-mix energy ratio across bins `18..373` in each channel using a `[0, 1]` clipped mask and energy floor without reconstructing a waveform.
- **Two-pass fusion** (`src/audio/engine/vocal_spectrum.rs`): Lily takes an ~800 ms median at each tenth of a second (`radius = 10` at 25 Hz). Only uncertain windows whose peak smoothed event score falls in `[0.03, 0.45)` run Open-Unmix refinement (`radius = 17` at ~43.07 Hz), requiring `events * vocals >= 0.03`. Otherwise the event threshold is `0.20` for clear windows or `0.15` for uncertain unrefined windows. `MusicCues` pads sung ticks by one tenth of a second on each side so fades never clip word edges.
- **Power & cancellation**: Windows Battery Saver skips Open-Unmix refinement; uncertain positive detections are kept as provisional cues while weaker unrefined detections stay unknown so a later play can refine them. Stopping playback or disabling Automix cancels pending inference between blocks and LSTM steps.

## Model lifetime

- Reusable activation workspaces (`EventsWorkspace`, `VocalsWorkspace`) are released immediately after each prediction while weights stay warm across adjacent scans.
- Idle timers evict Open-Unmix HQ after 60 seconds and EfficientSED / Beat This! after idle playback or trimming (`trim_idle`).
- Failed loads wait 30 seconds before retrying and stop permanently after three consecutive failures (or immediately when a weight file is missing).
