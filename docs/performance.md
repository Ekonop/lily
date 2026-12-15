# Performance checks

Lily's benchmarks run offline. They measure individual operations, so their ratios cannot be added together or extrapolated to an entire listening session. The main costs of playing a song still include its encoded audio, decoding, rendering and any enabled effects.

## Run locally

After the [build prerequisites](../README.md) and dependencies are in place, run this from PowerShell in the project root.

```powershell
./scripts/benchmark.ps1 -LimiterBase 9af53a4
```

The script uses Idle priority, one logical processor, one build job and one test thread. It requests an offline CI test build and prints its executable path. For repeated measurements of the same build, pass that path as `-TestBinary` to skip Cargo. Rebuild after source changes. The limiter is a small standalone Rust module and is compiled separately with optimisation on each run. Omit `-LimiterBase` to time just the current limiter.

By default the tests use generated tracks. Optional inputs let you replay a local queue, compare snapshot sizes and model bandwidth using cached audio file lengths. Set `$testExe` to the test executable path printed above. The runner reads those inputs without modifying them. It never needs account files. The session benchmark writes generated data to a temporary directory.

```powershell
$data = Join-Path $env:APPDATA 'Lily'
./scripts/benchmark.ps1 -TestBinary $testExe -LimiterBase 9af53a4 `
    -SessionPath (Join-Path $data 'session.json') `
    -HistoryPath (Join-Path $data 'history.json') `
    -AudioDirectory (Join-Path $data 'audio')
```

## Measurements

The baseline is commit `9af53a4`. Timings are medians on one Windows machine with foreground work running. Queue, search, artwork and storage comparisons use the unoptimised CI profile and paired reference paths in the same test executable. The queue benchmark isolates row formatting and model updates, excluding artwork lookup, download indexing, layout and rendering. The search comparison uses already folded keys on both paths.

| Workload | Before | After |
| --- | ---: | ---: |
| Local 42-track queue, next-song preview | 51.2 µs | 1.27 µs |
| 3,000-track queue, 18 rows requested | 3.72 ms | 20.8 µs |
| Six successive search queries over 5,000 rows | 1.29 ms | 376 µs |
| 400 thumbnail inserts alongside a 640 px cover | 624 µs | 197 µs |
| Capture 500 history entries for a background save | 80.8 µs | 32 ns |
| Compress a 1,000-track playlist | 32.2 ms | 11.6 ms |
| Capture and atomically save a new position in a 500-track queue | 7.73 ms | 1.43 ms |

### Memory and storage

- A 3,000-song queue previously held an extra 288,000-byte array of formatted rows, plus their strings. Slint now requests rows on demand. Lily still retains the playback queue. History snapshots share their underlying collections until a write overlaps an edit.
- A complete in-memory audio block now goes straight to the cache writer. This removes a 1 MiB scratch allocation and a copy of every block. Spilled blocks use up to 256 KiB of scratch space.
- With 500 generated tracks, the full session and its latest position occupied 21,701 bytes combined, down from 141,261 bytes. A subsequent position save wrote 94 bytes, a 99.93% reduction in logical bytes written. The file system can still allocate whole clusters and update metadata.
- Re-encoding the local 500-track history took it from 163,661 to 73,832 bytes. The 42-track queue payload went from 13,357 to 5,989 bytes before adding its snapshot ID and bookmark. Compression trades some CPU time on full saves for smaller files. Cached audio and artwork are unaffected by this file format change.

### Audio and bandwidth

For a separate playback check, FFmpeg supplied 12 seconds of 48 kHz stereo PCM starting 30 seconds into each of five cached tracks. The optimised Rust limiters processed the same 6,000 blocks of 480 frames at each gain. All output samples matched bit for bit. Median thread cycles per block at unity gain fell from 9,594 to 6,980. At 0.65 gain they fell from 5,409 to 574. These figures include the common input copy and exclude decoding. Frequent peaks leave less opportunity for the fast path. FFmpeg was used only for this offline comparison. Lily gained no runtime dependency. The script's synthetic signal benchmarks exercise both cases without music files. The normal-level synthetic block fell from 1,128 to 100 ns, while blocks with recurring peaks changed little at 2,142 to 2,065 ns.

The range replay uses 45 local audio lengths. It models direct streams discarded after warming, before promotion and without further decoder demand. Requested payload including the 32 KiB heads fell from 46,405,196 to 23,439,622 bytes. Follow-up ranges fell from 89 to 45. **This is a simulation.** Tracks played to completion still need their audio. Decoder probes and Automix can request more, and SABR has its own transfer behaviour. The 512 KiB cap matches normal startup. Reducing it to 256 KiB would save another 11.6 MB in this discard scenario but add a round trip on the usual path to playback.

## Regression checks

The default Rust tests cover lazy row construction, selection and artwork after edits, multilingual search equivalence, stale search generations, cover expiry, concurrent artwork requests, limiter peaks and non-finite samples, queued stream demand and promotion, and snapshot recovery. They check behaviour and work limits without timing thresholds. Timing tests are explicitly opt-in because scheduler load and disk latency vary.

Session and history lists of 32 tracks or more use gzip, which the existing JSON reader recognises. An unchanged, successfully written queue can use `session.position.json` for its latest cursor. Keep that file together with `session.json` when moving a session. A missing, corrupt or mismatched cursor falls back to the full snapshot. Older builds read the full snapshot and ignore the cursor. Edits, changed queue flags, a sliding 500-song window or an unconfirmed prior save require a fresh snapshot.
