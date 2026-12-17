//! Crossfeed, mono and balance for headphones, run in the device callback
//! after the equaliser and the reverb so a change is heard at once.

use std::f32::consts::{FRAC_PI_4, PI, SQRT_2};

use serde::{Deserialize, Serialize};

/// The other side's sound under about 700 Hz is fed across.
const CUT_HZ: f32 = 700.0;
/// How long a change takes, so turning one on or off never clicks.
const RAMP_SECS: f32 = 0.05;
/// As in the equaliser: denormal filter memory would slow every sample.
const DENORMAL: f32 = 1e-20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Crossfeed {
    #[default]
    Off,
    Light,
    Medium,
    Strong,
}

impl Crossfeed {
    pub fn index(self) -> i32 {
        self as i32
    }

    pub fn from_index(i: i32) -> Self {
        match i {
            1 => Crossfeed::Light,
            2 => Crossfeed::Medium,
            3 => Crossfeed::Strong,
            _ => Crossfeed::Off,
        }
    }

    /// G, the feed's share of a side's lows, with G / (1 - G) the feed's
    /// level under the direct side's: 9.5, 4.5 (bs2b's default) and 3 dB.
    fn feed(self) -> f32 {
        match self {
            Crossfeed::Off => 0.0,
            Crossfeed::Light => 0.250_9,
            Crossfeed::Medium => 0.373_3,
            Crossfeed::Strong => 0.414_5,
        }
    }
}

#[derive(Debug)]
pub(super) struct Stereo {
    pub(super) crossfeed: Crossfeed,
    pub(super) mono: bool,
    /// -1 is the left side alone, 1 the right.
    pub(super) balance: f32,
    /// The feed, mono and balance heard, moving towards the settings a step
    /// a frame; all zero is idle.
    now: [f32; 3],
    /// Each side's gain for the balance heard, worked out only as it moves.
    gains: [f32; 2],
    /// Each side low-passed, for the crossfeed.
    lows: [f32; 2],
    /// The low-pass's coefficient, for `rate`.
    pole: f32,
    rate: u32,
}

impl Default for Stereo {
    fn default() -> Self {
        Self {
            crossfeed: Crossfeed::Off,
            mono: false,
            balance: 0.0,
            now: [0.0; 3],
            gains: [1.0; 2],
            lows: [0.0; 2],
            pole: 0.0,
            rate: 0,
        }
    }
}

/// Constant-power gains, so a sound panned keeps its loudness; sine on both
/// sides since sin(0) is exactly 0 in f32 where cos(pi/2) isn't.
fn sides(balance: f32) -> [f32; 2] {
    if balance == 0.0 {
        return [1.0; 2];
    }
    [1.0 - balance, 1.0 + balance].map(|x| (x * FRAC_PI_4).sin() * SQRT_2)
}

impl Stereo {
    pub(super) fn reset(&mut self) {
        self.lows = [0.0; 2];
    }

    pub(super) fn process(&mut self, samples: &mut [f32], rate: u32, channels: usize) {
        let target = [
            self.crossfeed.feed(),
            f32::from(u8::from(self.mono)),
            self.balance,
        ];
        // shortcut: a mono track opens a 1-channel device, so none of this
        // applies to it; open a stereo device for it should balance matter.
        if channels != 2 || rate == 0 || (target == [0.0; 3] && self.now == [0.0; 3]) {
            self.lows = [0.0; 2];
            return;
        }
        if rate != self.rate {
            self.pole = 1.0 - (-2.0 * PI * CUT_HZ / rate as f32).exp();
            self.rate = rate;
        }
        let mut frames = samples.as_chunks_mut::<2>().0;
        if self.now != target {
            const SUB_BLOCK: usize = 16;
            let step = 1.0 / (RAMP_SECS * rate as f32);
            while !frames.is_empty() && self.now != target {
                let panning = self.now[2] != target[2];
                let sub = if panning {
                    let gap = (target[2] - self.now[2]).abs();
                    let steps_left = (gap / step).ceil() as usize;
                    frames.len().min(SUB_BLOCK).min(steps_left.max(1))
                } else {
                    frames.len().min(SUB_BLOCK)
                };
                let (block, rest) = frames.split_at_mut(sub);
                frames = rest;
                let g0 = self.gains;
                let (g1, dg) = if panning {
                    let gap = target[2] - self.now[2];
                    let delta = step * sub as f32;
                    let b_end = if gap.abs() <= delta {
                        target[2]
                    } else {
                        self.now[2] + delta.copysign(gap)
                    };
                    self.now[2] = b_end;
                    let g1 = sides(b_end);
                    self.gains = g1;
                    let inv = 1.0 / sub as f32;
                    (g1, [(g1[0] - g0[0]) * inv, (g1[1] - g0[1]) * inv])
                } else {
                    (g0, [0.0, 0.0])
                };
                let pole = self.pole;
                let [mut feed, mut mono] = [self.now[0], self.now[1]];
                let [mut low_l, mut low_r] = self.lows;
                let run_lpf = feed != 0.0 || target[0] != 0.0;
                for (i, frame) in block.iter_mut().enumerate() {
                    feed = if feed < target[0] {
                        (feed + step).min(target[0])
                    } else {
                        (feed - step).max(target[0])
                    };
                    mono = if mono < target[1] {
                        (mono + step).min(target[1])
                    } else {
                        (mono - step).max(target[1])
                    };
                    let [gl, gr] = if !panning {
                        g0
                    } else if i + 1 == sub {
                        g1
                    } else {
                        let k = (i + 1) as f32;
                        [g0[0] + dg[0] * k, g0[1] + dg[1] * k]
                    };
                    let [mut l, mut r] = *frame;
                    if run_lpf {
                        low_l += pole * (l - low_l);
                        low_r += pole * (r - low_r);
                        let shift = feed * (low_r - low_l);
                        (l, r) = (l + shift, r - shift);
                    }
                    let shift = mono * 0.5 * (r - l);
                    let (l, r) = (l + shift, r - shift);
                    *frame = [l * gl, r * gr];
                }
                self.now[0] = feed;
                self.now[1] = mono;
                self.lows = if run_lpf { [low_l, low_r] } else { [0.0; 2] };
            }
        }
        if !frames.is_empty() {
            self.process_steady(frames);
        }
        for z in &mut self.lows {
            if z.abs() < DENORMAL || !z.is_finite() {
                *z = 0.0;
            }
        }
    }

    fn process_steady(&mut self, frames: &mut [[f32; 2]]) {
        let [feed, mono, _] = self.now;
        let [gl, gr] = self.gains;
        let neutral_gains = gl == 1.0 && gr == 1.0;
        // Crossfeed cancels in mono since (l + shift) + (r - shift) == l + r.
        if feed == 0.0 || mono == 1.0 {
            self.lows = [0.0; 2];
            if mono == 0.0 {
                if !neutral_gains {
                    for frame in frames {
                        frame[0] *= gl;
                        frame[1] *= gr;
                    }
                }
            } else if mono == 1.0 {
                if neutral_gains {
                    for frame in frames {
                        let m = (frame[0] + frame[1]) * 0.5;
                        *frame = [m, m];
                    }
                } else {
                    let (hl, hr) = (0.5 * gl, 0.5 * gr);
                    for frame in frames {
                        let sum = frame[0] + frame[1];
                        *frame = [sum * hl, sum * hr];
                    }
                }
            } else {
                let m_half = mono * 0.5;
                for frame in frames {
                    let [l, r] = *frame;
                    let shift = m_half * (r - l);
                    *frame = [(l + shift) * gl, (r - shift) * gr];
                }
            }
            return;
        }
        let pole = self.pole;
        let [mut low_l, mut low_r] = self.lows;
        if mono == 0.0 {
            if neutral_gains {
                for frame in frames {
                    let [l, r] = *frame;
                    low_l += pole * (l - low_l);
                    low_r += pole * (r - low_r);
                    let shift = feed * (low_r - low_l);
                    *frame = [l + shift, r - shift];
                }
            } else {
                for frame in frames {
                    let [l, r] = *frame;
                    low_l += pole * (l - low_l);
                    low_r += pole * (r - low_r);
                    let shift = feed * (low_r - low_l);
                    *frame = [(l + shift) * gl, (r - shift) * gr];
                }
            }
        } else {
            let m_half = mono * 0.5;
            if neutral_gains {
                for frame in frames {
                    let [l, r] = *frame;
                    low_l += pole * (l - low_l);
                    low_r += pole * (r - low_r);
                    let shift = feed * (low_r - low_l);
                    let (l, r) = (l + shift, r - shift);
                    let shift = m_half * (r - l);
                    *frame = [l + shift, r - shift];
                }
            } else {
                for frame in frames {
                    let [l, r] = *frame;
                    low_l += pole * (l - low_l);
                    low_r += pole * (r - low_r);
                    let shift = feed * (low_r - low_l);
                    let (l, r) = (l + shift, r - shift);
                    let shift = m_half * (r - l);
                    *frame = [(l + shift) * gl, (r - shift) * gr];
                }
            }
        }
        self.lows = [low_l, low_r];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    /// A second of stereo frames, settled past any ramp.
    fn run(stereo: &mut Stereo, frame: [f32; 2]) -> [f32; 2] {
        let mut samples = [frame; 48_000];
        stereo.process(samples.as_flattened_mut(), RATE, 2);
        samples[47_999]
    }

    #[test]
    fn idle_leaves_samples_alone() {
        let music: Vec<f32> = (0..960).map(|i| (i as f32 * 0.37).sin()).collect();
        let mut samples = music.clone();
        let mut stereo = Stereo::default();
        stereo.process(&mut samples, RATE, 2);
        assert_eq!(samples, music);

        stereo.mono = true;
        stereo.process(&mut samples, RATE, 1);
        assert_eq!(samples, music, "a mono track is left alone");
    }

    #[test]
    fn mono_sums_the_sides() {
        let mut stereo = Stereo {
            mono: true,
            ..Default::default()
        };
        assert_eq!(run(&mut stereo, [0.5, 0.25]), [0.375, 0.375]);
    }

    #[test]
    fn balance_moves_the_sound_and_keeps_its_power() {
        for (balance, gains) in [
            (0.0, [1.0, 1.0]),
            (-1.0, [SQRT_2, 0.0]),
            (1.0, [0.0, SQRT_2]),
        ] {
            assert_eq!(sides(balance), gains, "{balance}");
            let mut stereo = Stereo {
                balance,
                ..Default::default()
            };
            assert_eq!(run(&mut stereo, [1.0, 1.0]), gains, "{balance}");
        }
        for balance in [-0.75, -0.25, 0.5, 0.9] {
            let [l, r] = sides(balance);
            assert!((l * l + r * r - 2.0).abs() < 1e-5, "{balance}");
            assert_eq!(l > r, balance < 0.0, "{balance}");
        }
    }

    #[test]
    fn a_settled_balance_works_its_gains_out_once() {
        let mut stereo = Stereo {
            balance: 0.5,
            ..Default::default()
        };
        assert_eq!(run(&mut stereo, [1.0, 1.0]), sides(0.5));
        // Left as they are, as the balance is no longer moving.
        stereo.gains = [0.25, 0.75];
        assert_eq!(run(&mut stereo, [1.0, 1.0]), [0.25, 0.75]);
    }

    #[test]
    fn crossfeed_keeps_the_centre_and_leaks_the_sides() {
        let mut stereo = Stereo {
            crossfeed: Crossfeed::Medium,
            ..Default::default()
        };
        let [l, r] = run(&mut stereo, [0.5, 0.5]);
        assert!((l - 0.5).abs() < 1e-6 && (r - 0.5).abs() < 1e-6, "{l} {r}");

        // A steady sound on the left alone is low enough to be fed across.
        for (crossfeed, db) in [
            (Crossfeed::Light, -9.5),
            (Crossfeed::Strong, -3.0),
            (Crossfeed::Medium, -4.5),
        ] {
            stereo.crossfeed = crossfeed;
            let [l, r] = run(&mut stereo, [0.5, 0.0]);
            let feed_db = 20.0 * (r / l).log10();
            assert!((feed_db - db).abs() < 0.05, "{crossfeed:?}: {feed_db} dB");
        }
        assert_eq!(
            Crossfeed::from_index(Crossfeed::Strong.index()),
            Crossfeed::Strong
        );

        // Highs stay where they are.
        let mut samples: Vec<f32> = (0..9_600)
            .flat_map(|i| [if i % 2 == 0 { 0.5 } else { -0.5 }, 0.0])
            .collect();
        stereo.process(&mut samples, RATE, 2);
        let tail = &samples[9_600..];
        let peak = |side: usize| {
            tail.iter()
                .skip(side)
                .step_by(2)
                .fold(0f32, |m, s| m.max(s.abs()))
        };
        assert!(peak(0) > 0.45, "{}", peak(0));
        assert!(peak(1) < 0.05, "{}", peak(1));
    }

    #[test]
    fn turning_on_ramps_and_off_passes_through_again() {
        let mut stereo = Stereo {
            mono: true,
            ..Default::default()
        };
        let mut samples = [[1.0, 0.0]; 4_800];
        stereo.process(samples.as_flattened_mut(), RATE, 2);
        let steps = samples.windows(2).map(|w| (w[1][0] - w[0][0]).abs());
        assert!(steps.fold(0f32, f32::max) < 0.001, "no step");
        assert_eq!(samples[0][0], 1.0 - 0.5 / 2_400.0, "a frame's step in");
        assert_eq!(samples[4_799], [0.5, 0.5], "all the way in after 50 ms");

        stereo.mono = false;
        run(&mut stereo, [0.5, 0.0]);
        let music = [0.3, -0.7, 0.1, 0.9];
        let mut samples = music;
        stereo.process(&mut samples, RATE, 2);
        assert_eq!(samples, music, "idle again once ramped out");
    }

    #[test]
    fn steady_mono_with_crossfeed_skips_lpf_and_matches_mono_sum() {
        let mut stereo = Stereo {
            crossfeed: Crossfeed::Strong,
            mono: true,
            balance: 0.25,
            ..Default::default()
        };
        let settled = run(&mut stereo, [0.6, 0.2]);
        let [gl, gr] = sides(0.25);
        assert!((settled[0] - 0.4 * gl).abs() < 1e-6);
        assert!((settled[1] - 0.4 * gr).abs() < 1e-6);
        assert_eq!(stereo.lows, [0.0; 2], "crossfeed LPF stays cleared in mono");
    }
}
