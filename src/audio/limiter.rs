//! Lookahead peak limiter, last in the device callback: it sees a peak 2 ms
//! early, so it eases the gain down rather than stepping it.

/// -1 dBFS, a little headroom for the device's own resampling.
const CEILING: f32 = 0.891_250_9;
const LOOKAHEAD_SECS: f32 = 0.002;
/// Time constant of the gain coming back up after a peak.
const RELEASE_SECS: f32 = 0.1;
/// Released towards a touch past 1, so it lands exactly on 1 rather than
/// creeping up on it forever.
const RELEASE_TO: f32 = 1.001;
// Chunk large buffers so a single peak stays local to one 256-frame sub-block.
const SUB_BLOCK_FRAMES: usize = 256;

/// Sized for the device in `prepare`, so the callback never allocates.
#[derive(Default)]
pub(super) struct Limiter {
    rate: u32,
    channels: usize,
    /// The last `window - 1` frames, interleaved, played out next.
    delay: Box<[f32]>,
    /// Scratch buffer for bulk delay-line swaps on the idle fast path.
    scratch_delay: Box<[f32]>,
    /// Each window frame's gain after release, averaged for a smooth attack.
    gains: Box<[f32]>,
    inv_window: f64,
    sum: f64,
    /// Rising (frame, wanted gain) pairs: the front is the window's lowest.
    /// Sized to a power of two so ring indexing uses `& low_mask`.
    lows: Box<[(u32, f32)]>,
    low_mask: usize,
    low_head: usize,
    low_len: usize,
    /// Where the next frame goes in `delay` and in `gains`.
    delay_at: usize,
    gain_at: usize,
    frame: u32,
    /// The gain after release, before the average.
    release: f32,
    coef: f32,
    /// Frames since one wanted less than full gain, and since one had sound.
    since_peak: usize,
    since_sound: usize,
}

#[inline(always)]
fn wrap_inc(i: usize, len: usize) -> usize {
    let next = i + 1;
    if next == len { 0 } else { next }
}

// Checks 64 stereo frames at a time for early exit; ordered compare rejects NaN and Inf too.
fn below_ceiling(samples: &[f32]) -> bool {
    for chunk in samples.chunks(128) {
        if !chunk.iter().fold(true, |ok, s| ok & (s.abs() <= CEILING)) {
            return false;
        }
    }
    true
}

impl Limiter {
    /// Sizes it for a device opening, before its callback runs, and clears it.
    pub(super) fn prepare(&mut self, rate: u32, channels: usize) {
        if (rate, channels) != (self.rate, self.channels) {
            let window = ((LOOKAHEAD_SECS * rate as f32).round() as usize).max(1);
            let low_cap = window.next_power_of_two();
            (self.rate, self.channels) = (rate, channels);
            self.delay = vec![0.0; (window - 1) * channels].into();
            self.scratch_delay = vec![0.0; (window - 1) * channels].into();
            self.gains = vec![1.0; window].into();
            self.inv_window = 1.0 / window as f64;
            self.lows = vec![(0, 1.0); low_cap].into();
            self.low_mask = low_cap - 1;
            self.coef = 1.0 - (-1.0 / (RELEASE_SECS * rate.max(1) as f32)).exp();
        }
        self.reset();
    }

    fn reset(&mut self) {
        self.delay.fill(0.0);
        self.delay_at = 0;
        self.since_sound = self.gains.len();
        self.reset_gain();
    }

    /// For a seek or load: what it holds fades out at the gain it had rather
    /// than stopping mid-wave, then it limits afresh.
    pub(super) fn cut(&mut self) {
        let (held, channels) = (self.gains.len().saturating_sub(1), self.channels);
        if held == 0 {
            return self.reset();
        }
        let gain = (self.sum * self.inv_window) as f32;
        let mut sound = false;
        // Oldest first, the order they play out in.
        let mut idx = self.delay_at;
        for played in 0..held {
            let at = idx * channels;
            idx = wrap_inc(idx, held);
            let frame = &mut self.delay[at..][..channels];
            let mut peak = 0f32;
            for s in frame.iter_mut() {
                if !s.is_finite() {
                    *s = 0.0;
                }
                peak = peak.max(s.abs());
            }
            // A peak caught mid-attack still gets its own turn-down.
            let want = if peak > CEILING { CEILING / peak } else { 1.0 };
            let scale = gain.min(want) * (held - played) as f32 / (held + 1) as f32;
            frame.iter_mut().for_each(|s| *s *= scale);
            sound |= peak > 0.0;
        }
        // Not drained while it holds sound, so the callback plays it out.
        self.since_sound = if sound { 0 } else { self.gains.len() };
        self.reset_gain();
    }

    fn reset_gain(&mut self) {
        self.gains.fill(1.0);
        self.sum = self.gains.len() as f64;
        (self.low_head, self.low_len, self.release, self.since_peak) =
            (0, 0, 1.0, self.gains.len());
    }

    /// Whether nothing of the music is still held back in the delay.
    pub(super) fn drained(&self) -> bool {
        self.since_sound >= self.gains.len().saturating_sub(1)
    }

    /// Limits `samples`, played out a constant `window - 1` frames late;
    /// left alone until `prepare` sized it for this format.
    pub(super) fn process(&mut self, samples: &mut [f32], rate: u32, channels: usize) {
        let window = self.gains.len();
        if (rate, channels) != (self.rate, self.channels) || window == 0 || channels == 0 {
            return;
        }
        let whole = samples.len() - samples.len() % channels;
        if whole == 0 {
            return;
        }
        let samples = &mut samples[..whole];
        let frames = whole / channels;
        let held = window - 1;
        if self.low_len == 0 && below_ceiling(samples) {
            self.process_quiet(samples, channels, held, window);
            return;
        }
        if frames <= SUB_BLOCK_FRAMES {
            self.process_active(samples, channels, held, window);
            return;
        }
        for sub in samples.chunks_mut(SUB_BLOCK_FRAMES * channels) {
            if self.low_len == 0 && below_ceiling(sub) {
                self.process_quiet(sub, channels, held, window);
            } else {
                self.process_active(sub, channels, held, window);
            }
        }
    }

    // Fast path when no peaks sit in the window: bulk delay plus any remaining release tail.
    fn process_quiet(&mut self, samples: &mut [f32], channels: usize, held: usize, window: usize) {
        let frames = samples.len() / channels;
        self.since_sound = match samples.iter().rposition(|&s| s != 0.0) {
            Some(last) => frames - 1 - last / channels,
            None => self.since_sound.saturating_add(frames),
        };
        self.delay_block(samples, channels, held, frames);
        if self.since_peak >= window {
            return;
        }
        if channels == 2 {
            for frame in samples.as_chunks_mut::<2>().0 {
                let gain = self.step_envelope(1.0, window);
                if self.since_peak >= window {
                    break;
                }
                frame[0] *= gain;
                frame[1] *= gain;
            }
        } else {
            for frame in samples.chunks_exact_mut(channels) {
                let gain = self.step_envelope(1.0, window);
                if self.since_peak >= window {
                    break;
                }
                for s in frame {
                    *s *= gain;
                }
            }
        }
    }

    fn process_active(&mut self, samples: &mut [f32], channels: usize, held: usize, window: usize) {
        if channels == 2 {
            for frame in samples.as_chunks_mut::<2>().0 {
                let l = if frame[0].is_finite() { frame[0] } else { 0.0 };
                let r = if frame[1].is_finite() { frame[1] } else { 0.0 };
                let peak = l.abs().max(r.abs());
                let gain = self.step_gain(peak, window);
                let (out_l, out_r) = if held > 0 {
                    let at = self.delay_at * 2;
                    let out = (self.delay[at], self.delay[at + 1]);
                    self.delay[at] = l;
                    self.delay[at + 1] = r;
                    self.delay_at = wrap_inc(self.delay_at, held);
                    out
                } else {
                    (l, r)
                };
                // Clamped too, should rounding leave a hair over full scale.
                frame[0] = (out_l * gain).clamp(-1.0, 1.0);
                frame[1] = (out_r * gain).clamp(-1.0, 1.0);
            }
        } else {
            for frame in samples.chunks_exact_mut(channels) {
                let mut peak = 0f32;
                for s in frame.iter_mut() {
                    if !s.is_finite() {
                        *s = 0.0;
                    }
                    peak = peak.max(s.abs());
                }
                let gain = self.step_gain(peak, window);
                self.delay_frame(frame, held);
                for sample in frame {
                    // Clamped too, should rounding leave a hair over full scale.
                    *sample = (*sample * gain).clamp(-1.0, 1.0);
                }
            }
        }
    }

    #[inline(always)]
    fn step_envelope(&mut self, low: f32, window: usize) -> f32 {
        // Down at once to the window's lowest, back up over `RELEASE_SECS`.
        self.release = (self.release + (RELEASE_TO - self.release) * self.coef)
            .min(1.0)
            .min(low);
        self.since_peak = if self.release < 1.0 {
            0
        } else {
            self.since_peak.saturating_add(1)
        };
        // Averaged over the window, every gain it holds is at most the
        // want of the frame now leaving the delay, so it reaches it in time.
        let slot = &mut self.gains[self.gain_at];
        self.sum += f64::from(self.release) - f64::from(*slot);
        *slot = self.release;
        self.gain_at = wrap_inc(self.gain_at, window);
        if self.since_peak >= window {
            // Snapped back, so rounding leaves nothing below 1 once idle.
            self.sum = window as f64;
            1.0
        } else {
            (self.sum * self.inv_window) as f32
        }
    }

    #[inline(always)]
    fn step_gain(&mut self, peak: f32, window: usize) -> f32 {
        self.since_sound = if peak > 0.0 {
            0
        } else {
            self.since_sound.saturating_add(1)
        };
        let mask = self.low_mask;
        // Fallen out of the window, making room for this frame's.
        if self.low_len > 0
            && self.frame.wrapping_sub(self.lows[self.low_head].0) as usize >= window
        {
            self.low_head = (self.low_head + 1) & mask;
            self.low_len -= 1;
        }
        // Only peaks constrain the gain. During release the window is
        // typically empty for tens of thousands of frames.
        if peak > CEILING {
            let want = CEILING / peak;
            // A newer, lower want makes any higher one before it irrelevant.
            while self.low_len > 0 {
                let back = (self.low_head + self.low_len - 1) & mask;
                if self.lows[back].1 < want {
                    break;
                }
                self.low_len -= 1;
            }
            self.lows[(self.low_head + self.low_len) & mask] = (self.frame, want);
            self.low_len += 1;
        }
        self.frame = self.frame.wrapping_add(1);
        let low = if self.low_len == 0 {
            1.0
        } else {
            self.lows[self.low_head].1
        };
        self.step_envelope(low, window)
    }

    /// Delays an entire idle buffer in bulk, normalizing `delay_at` to 0 when
    /// `samples` is at least as long as the delay line.
    fn delay_block(&mut self, samples: &mut [f32], channels: usize, held: usize, frames: usize) {
        let dlen = self.delay.len();
        if dlen == 0 {
            return;
        }
        let slen = samples.len();
        let split = self.delay_at * channels;
        if slen >= dlen {
            self.scratch_delay.copy_from_slice(&samples[slen - dlen..]);
            samples.copy_within(..slen - dlen, dlen);
            let first = dlen - split;
            samples[..first].copy_from_slice(&self.delay[split..]);
            if split > 0 {
                samples[first..dlen].copy_from_slice(&self.delay[..split]);
            }
            std::mem::swap(&mut self.delay, &mut self.scratch_delay);
            self.delay_at = 0;
        } else {
            let first = (dlen - split).min(slen);
            samples[..first].swap_with_slice(&mut self.delay[split..split + first]);
            let second = slen - first;
            if second > 0 {
                samples[first..].swap_with_slice(&mut self.delay[..second]);
            }
            let next = self.delay_at + frames;
            self.delay_at = if next >= held { next - held } else { next };
        }
    }

    /// Swaps `frame` for the one `held` frames before it.
    fn delay_frame(&mut self, frame: &mut [f32], held: usize) {
        if held > 0 {
            let channels = frame.len();
            frame.swap_with_slice(&mut self.delay[self.delay_at * channels..][..channels]);
            self.delay_at = wrap_inc(self.delay_at, held);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    fn limiter(channels: usize) -> Limiter {
        let mut limiter = Limiter::default();
        limiter.prepare(RATE, channels);
        limiter
    }

    #[test]
    fn bulk_peak_check_rejects_every_non_finite_or_over_limit_lane() {
        let mut samples = [-CEILING; 97];
        assert!(below_ceiling(&samples));
        for bits in [
            CEILING.to_bits() + 1,
            f32::INFINITY.to_bits(),
            f32::NAN.to_bits(),
            0x7f80_0001, // signalling NaN
        ] {
            for i in 0..samples.len() {
                for sign in [0, 1 << 31] {
                    samples[i] = f32::from_bits(bits | sign);
                    assert!(!below_ceiling(&samples));
                }
                samples[i] = CEILING;
            }
        }
    }

    #[test]
    fn only_peaks_occupy_the_window_and_expire_even_across_counter_wrap() {
        let mut limiter = limiter(2);
        limiter.frame = u32::MAX - 10;
        let window = limiter.gains.len();
        let mut peaks = vec![0.0f32; window];
        let mut release = 1.0;
        for i in 0..window * 8 {
            let peak = match i {
                0 => 4.0,
                10 => 1.3,
                15 => 2.0,
                200..=400 => 4.0 - (i - 200) as f32 * 0.01,
                _ => 0.5,
            };
            limiter.step_gain(peak, window);
            peaks[i % window] = peak;
            let max = peaks.iter().copied().fold(0.0f32, f32::max);
            release = (release + (RELEASE_TO - release) * limiter.coef)
                .min(1.0)
                .min(CEILING / max);
            assert_eq!(limiter.release, release);
            assert_eq!(limiter.low_len == 0, max <= CEILING);
        }
    }

    #[test]
    fn delays_quiet_music_by_a_constant_and_leaves_it_alone() {
        let mut limiter = limiter(2);
        let held = limiter.delay.len() / 2;
        assert_eq!(held, 95, "2 ms at 48 kHz");
        let music: Vec<f32> = (0..9_600).map(|i| (i as f32 * 0.3).sin() * 0.8).collect();
        let mut samples = music.clone();
        limiter.process(&mut samples, RATE, 2);
        assert_eq!(samples[..held * 2], [0.0; 190]);
        assert_eq!(samples[held * 2..], music[..music.len() - held * 2]);
        assert!(!limiter.drained());
        let mut silence = vec![0.0; held * 2];
        limiter.process(&mut silence, RATE, 2);
        assert_eq!(
            silence,
            music[music.len() - held * 2..],
            "the tail comes out"
        );
        assert!(limiter.drained());
    }

    #[test]
    fn eases_down_before_a_peak_and_holds_the_ceiling() {
        let mut limiter = limiter(1);
        let held = limiter.delay.len();
        let mut samples = vec![0.5; 4_800];
        samples[2_000] = 4.0;
        let mut out = samples.clone();
        out.extend([0.0; 95]);
        limiter.process(&mut out, RATE, 1);
        let out = &out[held..];
        assert!(out.iter().all(|s| s.abs() <= CEILING + 1e-6));
        assert!((out[2_000] - CEILING).abs() < 1e-4, "{}", out[2_000]);
        // Gently down over the lookahead, no step.
        let steps = out[1_900..2_000].windows(2).map(|w| (w[1] - w[0]).abs());
        assert!(steps.fold(0f32, f32::max) < 0.01);
        assert_eq!(out[1_904], 0.5, "untouched until the lookahead");
        assert!(out[1_905] < 0.5 && out[1_905] > 0.49);
    }

    #[test]
    fn lets_go_in_about_a_tenth_of_a_second_and_rests_bit_exact() {
        let mut limiter = limiter(2);
        let mut loud: Vec<f32> = (0..9_600).map(|i| (i as f32 * 0.3).sin() * 4.0).collect();
        limiter.process(&mut loud, RATE, 2);
        assert!(loud.iter().all(|s| s.abs() <= 1.0));
        assert!(
            loud.iter().any(|s| s.abs() > CEILING * 0.99),
            "reaching the ceiling"
        );
        let mut rest = vec![0.5; 96_000];
        limiter.process(&mut rest, RATE, 2);
        // 300 ms on, nearly all the way back.
        assert!(rest[28_800] > 0.47, "{}", rest[28_800]);
        assert_eq!(
            [rest[95_998], rest[95_999]].map(f32::to_bits),
            [0.5f32.to_bits(); 2]
        );
        assert!(limiter.since_peak >= limiter.gains.len(), "idle again");
        assert_eq!(limiter.sum, limiter.gains.len() as f64);
    }

    #[test]
    fn unprepared_or_another_format_passes_through() {
        let music = [2.0, -0.5, 0.25, 3.0];
        let mut samples = music;
        Limiter::default().process(&mut samples, RATE, 2);
        assert_eq!(samples, music);
        limiter(2).process(&mut samples, 44_100, 2);
        assert_eq!(samples, music);
    }

    #[test]
    fn reset_drops_what_it_held() {
        let mut limiter = limiter(2);
        limiter.process(&mut vec![4.0; 400], RATE, 2);
        limiter.reset();
        assert!(limiter.drained());
        let mut samples = vec![0.0; 400];
        limiter.process(&mut samples, RATE, 2);
        assert!(samples.iter().all(|&s| s == 0.0));
    }

    #[test]
    fn a_cut_fades_out_what_it_held_then_starts_afresh() {
        let mut limiter = limiter(1);
        let held = limiter.delay.len();
        let mut before = vec![4.0; 2_000];
        before.extend([0.5; 500]);
        limiter.process(&mut before, RATE, 1);
        let last = before[before.len() - 1];
        limiter.cut();
        assert!(!limiter.drained(), "still holding the faded music");
        let mut after = vec![0.5; 400];
        limiter.process(&mut after, RATE, 1);
        assert!(
            after[0] < last && after[0] > 0.9 * last,
            "{} {last}",
            after[0]
        );
        assert!(after[..held].windows(2).all(|w| w[1] < w[0]), "falling");
        assert!(after[held - 1] < 0.01, "{}", after[held - 1]);
        assert!(after[held..].iter().all(|&s| s == 0.5), "no limiting after");

        let mut silence = vec![0.0; held];
        limiter.cut();
        limiter.process(&mut silence, RATE, 1);
        assert!(silence.iter().all(|&s| s > 0.0), "held music played out");
        assert!(limiter.drained());
    }

    #[test]
    fn sanitises_non_finite_samples_and_bulk_delays_after_offset() {
        let mut limiter = limiter(2);
        let held = limiter.delay.len() / 2;
        // Advance delay_at to a non-zero offset with a short quiet buffer.
        let mut short: Vec<f32> = (0..40).map(|i| i as f32 * 0.01).collect();
        limiter.process(&mut short, RATE, 2);
        assert_eq!(limiter.delay_at, 20);
        // A longer quiet buffer normalises delay_at back to 0 and preserves order.
        let mut long: Vec<f32> = (0..400).map(|i| (i as f32 * 0.1).sin() * 0.5).collect();
        limiter.process(&mut long, RATE, 2);
        assert_eq!(limiter.delay_at, 0);
        assert_eq!(
            long[(held - 20) * 2..held * 2],
            (0..40).map(|i| i as f32 * 0.01).collect::<Vec<_>>()[..]
        );

        // Non-finite inputs never leak out as NaN or infinity.
        let mut bad = vec![0.25; 400];
        bad[10] = f32::NAN;
        bad[11] = f32::INFINITY;
        bad[12] = f32::NEG_INFINITY;
        limiter.process(&mut bad, RATE, 2);
        assert!(bad.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
        let mut flush = vec![0.0; held * 2];
        limiter.process(&mut flush, RATE, 2);
        assert!(flush.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    }

    #[test]
    fn cut_sanitises_non_finite_delay_samples() {
        let mut limiter = limiter(2);
        limiter.delay[0] = f32::NAN;
        limiter.delay[1] = f32::INFINITY;
        limiter.delay[2] = f32::NEG_INFINITY;
        limiter.delay[3] = 0.5;
        limiter.cut();
        assert!(
            limiter
                .delay
                .iter()
                .all(|s| s.is_finite() && s.abs() <= 1.0)
        );
        assert!(!limiter.drained());
    }

    #[test]
    fn release_tail_and_sub_block_chunking_match_single_frame_processing() {
        let mut chunked = limiter(2);
        let mut single = limiter(2);
        // Trigger a peak, let it leave the window, then process a long quiet buffer in one call.
        let mut block: Vec<f32> = (0..4_096).map(|i| (i as f32 * 0.17).sin() * 0.5).collect();
        block[40] = 3.0;
        let mut single_block = block.clone();
        chunked.process(&mut block, RATE, 2);
        for frame in single_block.as_chunks_mut::<2>().0 {
            single.process(frame, RATE, 2);
        }
        assert_eq!(block, single_block);
        assert_eq!(chunked.since_sound, single.since_sound);
        assert_eq!(chunked.since_peak, single.since_peak);

        // Drain into silence during the release tail so `process_quiet` updates `since_sound`.
        let mut silence = vec![0.0; 2_048];
        let mut single_silence = silence.clone();
        chunked.process(&mut silence, RATE, 2);
        for frame in single_silence.as_chunks_mut::<2>().0 {
            single.process(frame, RATE, 2);
        }
        assert_eq!(silence, single_silence);
        assert_eq!(chunked.drained(), single.drained());
    }
}

#[cfg(test)]
mod benchmark {
    use super::Limiter;
    use std::{hint::black_box, time::Instant};

    #[test]
    #[ignore = "manual timing of the 48 kHz device callback in an optimised build"]
    fn limiter_callbacks() {
        const BLOCKS: usize = 3_000;
        let mut music = [0.0f32; 960];
        for (i, sample) in music.iter_mut().enumerate() {
            *sample = (i as f32 * 0.3).sin() * 0.75;
        }
        for peaks in [false, true] {
            let mut elapsed = [0u128; 5];
            for trial in &mut elapsed {
                let mut limiter = Limiter::default();
                limiter.prepare(48_000, 2);
                let start = Instant::now();
                for i in 0..BLOCKS {
                    let mut block = *black_box(&music);
                    if peaks && i % 30 == 0 {
                        block[500] = 1.5;
                    }
                    limiter.process(&mut block, 48_000, 2);
                    black_box(&block);
                }
                *trial = start.elapsed().as_nanos();
            }
            elapsed.sort_unstable();
            eprintln!(
                "limiter, peaks={peaks}, median {:.1} ns / 480 stereo frames",
                elapsed[2] as f64 / BLOCKS as f64
            );
        }
    }
}
