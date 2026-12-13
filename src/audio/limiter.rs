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

/// Sized for the device in `prepare`, so the callback never allocates.
#[derive(Default)]
pub(super) struct Limiter {
    rate: u32,
    channels: usize,
    /// The last `window - 1` frames, interleaved, played out next.
    delay: Box<[f32]>,
    /// Each window frame's gain after release, averaged for a smooth attack.
    gains: Box<[f32]>,
    sum: f64,
    /// Rising (frame, wanted gain) pairs: the front is the window's lowest.
    lows: Box<[(u32, f32)]>,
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

impl Limiter {
    /// Sizes it for a device opening, before its callback runs, and clears it.
    pub(super) fn prepare(&mut self, rate: u32, channels: usize) {
        if (rate, channels) != (self.rate, self.channels) {
            let window = ((LOOKAHEAD_SECS * rate as f32).round() as usize).max(1);
            (self.rate, self.channels) = (rate, channels);
            self.delay = vec![0.0; (window - 1) * channels].into();
            self.gains = vec![1.0; window].into();
            self.lows = vec![(0, 1.0); window].into();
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
        let gain = (self.sum / self.gains.len() as f64) as f32;
        let mut sound = false;
        // Oldest first, the order they play out in.
        for played in 0..held {
            let at = (self.delay_at + played) % held * channels;
            let frame = &mut self.delay[at..][..channels];
            let peak = frame.iter().fold(0f32, |m, s| m.max(s.abs()));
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
        (self.low_len, self.release, self.since_peak) = (0, 1.0, self.gains.len());
    }

    /// Whether nothing of the music is still held back in the delay.
    pub(super) fn drained(&self) -> bool {
        self.since_sound >= self.gains.len().saturating_sub(1)
    }

    /// Limits `samples`, played out a constant `window - 1` frames late;
    /// left alone until `prepare` sized it for this format.
    pub(super) fn process(&mut self, samples: &mut [f32], rate: u32, channels: usize) {
        let window = self.gains.len();
        if (rate, channels) != (self.rate, self.channels) || window == 0 {
            return;
        }
        let held = window - 1;
        let idle = self.since_peak >= window;
        if idle && samples.iter().all(|s| s.abs() <= CEILING) {
            // Nothing to turn down: only the delay runs.
            self.low_len = 0;
            for frame in samples.chunks_exact_mut(channels) {
                let sound = frame.iter().any(|&s| s != 0.0);
                self.since_sound = if sound { 0 } else { self.since_sound + 1 };
                self.delay_frame(frame, held);
            }
            return;
        }
        for frame in samples.chunks_exact_mut(channels) {
            let peak = frame.iter().fold(0f32, |m, s| m.max(s.abs()));
            self.since_sound = if peak > 0.0 { 0 } else { self.since_sound + 1 };
            let want = if peak > CEILING { CEILING / peak } else { 1.0 };
            // Fallen out of the window, making room for this frame's.
            if self.low_len > 0
                && self.frame.wrapping_sub(self.lows[self.low_head].0) as usize >= window
            {
                self.low_head = (self.low_head + 1) % window;
                self.low_len -= 1;
            }
            // A newer, lower want makes any higher one before it irrelevant.
            while self.low_len > 0 {
                let back = (self.low_head + self.low_len - 1) % window;
                if self.lows[back].1 < want {
                    break;
                }
                self.low_len -= 1;
            }
            self.lows[(self.low_head + self.low_len) % window] = (self.frame, want);
            self.low_len += 1;
            self.frame = self.frame.wrapping_add(1);
            let low = self.lows[self.low_head].1;
            // Down at once to the window's lowest, back up over `RELEASE_SECS`.
            self.release = (self.release + (RELEASE_TO - self.release) * self.coef)
                .min(1.0)
                .min(low);
            self.since_peak = if self.release < 1.0 {
                0
            } else {
                self.since_peak + 1
            };
            // Averaged over the window, every gain it holds is at most the
            // want of the frame now leaving the delay, so it reaches it in time.
            let slot = &mut self.gains[self.gain_at];
            self.sum += f64::from(self.release) - f64::from(*slot);
            *slot = self.release;
            self.gain_at = (self.gain_at + 1) % window;
            let gain = if self.since_peak >= window {
                // Snapped back, so rounding leaves nothing below 1 once idle.
                self.sum = window as f64;
                1.0
            } else {
                (self.sum / window as f64) as f32
            };
            self.delay_frame(frame, held);
            for sample in frame {
                // Clamped too, should rounding leave a hair over full scale.
                *sample = (*sample * gain).clamp(-1.0, 1.0);
            }
        }
    }

    /// Swaps `frame` for the one `held` frames before it.
    fn delay_frame(&mut self, frame: &mut [f32], held: usize) {
        if held > 0 {
            let channels = frame.len();
            frame.swap_with_slice(&mut self.delay[self.delay_at * channels..][..channels]);
            self.delay_at = (self.delay_at + 1) % held;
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
}
