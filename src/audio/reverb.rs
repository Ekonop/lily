//! Reverb as in a room, a hall or a cathedral (Freeverb), in the device
//! callback after the equaliser, before the stereo stage and the limiter.

#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::*;

use serde::{Deserialize, Serialize};

/// Freeverb's delays in samples at 44.1 kHz: combs side by side, then
/// allpasses in turn.
const COMBS: [usize; 8] = [1116, 1188, 1277, 1356, 1422, 1491, 1557, 1617];
const ALLPASSES: [usize; 4] = [556, 441, 341, 225];
const TUNED_AT: f32 = 44_100.0;
/// Each further channel's delays are this much longer, so the sides differ.
const SPREAD: usize = 23;
/// Into the combs, so the eight summed stay near the music's level.
const INPUT: f32 = 0.015;
/// How long the wet level takes to change, so no change clicks.
const RAMP_SECS: f32 = 0.05;
/// As in the equaliser: denormal filter memory would slow every sample.
const DENORMAL: f32 = 1e-20;
/// Silence this long has rung out even the cathedral, about 90 dB down.
const RINGS_FOR_SECS: usize = 10;
/// Frames processed per comb/allpass sub-slice block (clamped to shortest line).
const BLOCK: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Reverb {
    #[default]
    Off,
    Room,
    Hall,
    Cathedral,
}

impl Reverb {
    pub fn index(self) -> i32 {
        self as i32
    }

    pub fn from_index(i: i32) -> Self {
        match i {
            1 => Reverb::Room,
            2 => Reverb::Hall,
            3 => Reverb::Cathedral,
            _ => Reverb::Off,
        }
    }

    /// Comb feedback, which sets how long the tail rings (about 0.9, 2 and
    /// 5 s), how much of its highs each pass loses, and its level: 6 to 8 dB
    /// under the music, as any quieter goes unheard.
    fn tuning(self) -> Option<(f32, f32, f32)> {
        match self {
            Reverb::Off => None,
            Reverb::Room => Some((0.78, 0.2, 1.1)),
            Reverb::Hall => Some((0.9, 0.25, 0.9)),
            Reverb::Cathedral => Some((0.96, 0.3, 0.7)),
        }
    }
}

/// The reverb as the device callback runs it.
pub(super) struct Stage {
    reverb: Reverb,
    /// How much of the space is heard, 0 to 1, with 0.5 its own level.
    pub(super) mix: f32,
    /// The wet level, moving towards the reverb's a step a frame.
    wet: f32,
    /// Feedback and damping, kept from the last reverb on as Off rings out.
    tuning: (f32, f32),
    /// Ramping out, as on a pause, for the device to close; until a reset.
    pub(super) closing: bool,
    /// The device's rate and channels, which the lines are sized for.
    rate: u32,
    channels: usize,
    /// A channel each, empty while off.
    lines: Vec<Line>,
    /// Frames in a row with nothing coming in.
    quiet: usize,
}

impl Default for Stage {
    fn default() -> Self {
        Self {
            reverb: Reverb::Off,
            mix: 0.5,
            wet: 0.0,
            tuning: (0.0, 0.0),
            closing: false,
            rate: 0,
            channels: 0,
            lines: Vec::new(),
            quiet: 0,
        }
    }
}

impl Stage {
    /// Sizes the lines for a device opening, before its callback runs.
    pub(super) fn prepare(&mut self, rate: u32, channels: usize) {
        if (rate, channels) == (self.rate, self.channels) {
            return;
        }
        (self.rate, self.channels, self.wet) = (rate, channels, 0.0);
        self.lines = match self.reverb {
            Reverb::Off => Vec::new(),
            _ => lines(rate, channels),
        };
    }

    /// The rate and channels to build lines for, should `reverb` need them.
    pub(super) fn wants_lines(&self, reverb: Reverb) -> Option<(u32, usize)> {
        (reverb != Reverb::Off && self.lines.is_empty() && self.rate > 0)
            .then_some((self.rate, self.channels))
    }

    /// Plays `reverb`, with `built` should it have wanted lines. Returns
    /// lines to free outside the lock: unneeded, or these, once off and
    /// rung out.
    pub(super) fn set(&mut self, reverb: Reverb, mut built: Vec<Line>) -> Vec<Line> {
        self.reverb = reverb;
        if let Some((feedback, damp, _)) = reverb.tuning() {
            self.tuning = (feedback, damp);
        }
        // Unless a device opened meanwhile, which built its own or wants another.
        if self.lines.is_empty() && built.len() == self.channels {
            std::mem::swap(&mut self.lines, &mut built);
        }
        if built.is_empty() {
            self.retire()
        } else {
            built
        }
    }

    /// The lines, once off and rung out, to free off the device's thread.
    pub(super) fn retire(&mut self) -> Vec<Line> {
        if self.reverb == Reverb::Off && self.wet == 0.0 {
            std::mem::take(&mut self.lines)
        } else {
            Vec::new()
        }
    }

    /// Whether lines turned off wait to ring out before `retire` frees them.
    pub(super) fn retiring(&self) -> bool {
        self.reverb == Reverb::Off && !self.lines.is_empty()
    }

    /// Ramps out for the device to close at another format, rather than
    /// cutting the tail; whether it has.
    pub(super) fn close(&mut self) -> bool {
        self.closing = true;
        self.dry()
    }

    /// Whether no reverb is mixed in, so closing would cut no tail.
    pub(super) fn dry(&self) -> bool {
        self.wet == 0.0
    }

    // Drops delay lines once the output stream closes so prepare rebuilds them on reopen.
    pub(super) fn release(&mut self) -> Vec<Line> {
        self.rate = 0;
        self.channels = 0;
        self.wet = 0.0;
        self.quiet = 0;
        self.closing = false;
        std::mem::take(&mut self.lines)
    }

    fn rung_out(&self) -> bool {
        self.quiet >= RINGS_FOR_SECS * self.rate as usize
    }

    /// Whether the callback can skip the stage: ramped out, and paused, off,
    /// or rung out with no music `playing` in.
    pub(super) fn rests(&self, paused: bool, playing: bool) -> bool {
        self.wet == 0.0
            && (paused
                || self.closing
                || self.reverb == Reverb::Off
                || self.mix == 0.0
                || self.lines.is_empty()
                || (!playing && self.rung_out()))
    }

    /// Mixes the reverb into `samples`, which the callback skips while it rests.
    pub(super) fn process(
        &mut self,
        samples: &mut [f32],
        rate: u32,
        channels: usize,
        paused: bool,
    ) {
        if rate != self.rate || channels != self.lines.len() || channels == 0 {
            return;
        }
        let target = match self.reverb.tuning() {
            Some((.., wet)) if !paused && !self.closing && !self.rung_out() => wet * self.mix * 2.0,
            _ => 0.0,
        };
        let step = 1.0 / (RAMP_SECS * rate as f32);
        let (feedback, damp) = self.tuning;
        // Freeverb feeds both sides' sum into every line.
        let gain = INPUT * 2.0 / channels as f32;
        let max_block = self
            .lines
            .iter()
            .map(|l| l.min_len)
            .min()
            .unwrap_or(1)
            .min(BLOCK);
        let (mut wet, mut quiet) = (self.wet, self.quiet);
        let mut inputs = [0.0f32; BLOCK];
        let mut wet_buf = [0.0f32; BLOCK];
        let mut wet_ramp = [0.0f32; BLOCK];
        let use_avx2 = crate::audio::has_avx2_fma();
        let whole = samples.len() - samples.len() % channels;

        for chunk in samples[..whole].chunks_mut(max_block * channels) {
            let b = chunk.len() / channels;
            if channels == 2 {
                for (inp_slot, frame) in inputs[..b].iter_mut().zip(chunk.as_chunks::<2>().0) {
                    let inp = (frame[0] + frame[1]) * gain;
                    let inp = if inp.is_finite() { inp } else { 0.0 };
                    *inp_slot = inp;
                    quiet = if inp == 0.0 {
                        quiet.saturating_add(1)
                    } else {
                        0
                    };
                }
            } else {
                for (inp_slot, frame) in inputs[..b].iter_mut().zip(chunk.chunks_exact(channels)) {
                    let inp = frame.iter().sum::<f32>() * gain;
                    let inp = if inp.is_finite() { inp } else { 0.0 };
                    *inp_slot = inp;
                    quiet = if inp == 0.0 {
                        quiet.saturating_add(1)
                    } else {
                        0
                    };
                }
            }

            let steady = wet == target;
            if !steady {
                for w in &mut wet_ramp[..b] {
                    wet = if wet < target {
                        (wet + step).min(target)
                    } else {
                        (wet - step).max(target)
                    };
                    *w = wet;
                }
            }

            if channels == 2 {
                let frames = chunk.as_chunks_mut::<2>().0;
                for (ch, line) in self.lines.iter_mut().enumerate() {
                    if !line.run_block(&inputs[..b], &mut wet_buf[..b], feedback, damp, use_avx2) {
                        line.clear();
                        wet_buf[..b].fill(0.0);
                    }
                    if steady {
                        if wet != 0.0 {
                            for (frame, &y) in frames.iter_mut().zip(&wet_buf[..b]) {
                                frame[ch] += wet * y;
                            }
                        }
                    } else {
                        for ((frame, &y), &w) in
                            frames.iter_mut().zip(&wet_buf[..b]).zip(&wet_ramp[..b])
                        {
                            frame[ch] += w * y;
                        }
                    }
                }
            } else {
                for (ch, line) in self.lines.iter_mut().enumerate() {
                    if !line.run_block(&inputs[..b], &mut wet_buf[..b], feedback, damp, use_avx2) {
                        line.clear();
                        wet_buf[..b].fill(0.0);
                    }
                    if steady {
                        if wet != 0.0 {
                            for (frame, &y) in chunk.chunks_exact_mut(channels).zip(&wet_buf[..b]) {
                                frame[ch] += wet * y;
                            }
                        }
                    } else {
                        for ((frame, &y), &w) in chunk
                            .chunks_exact_mut(channels)
                            .zip(&wet_buf[..b])
                            .zip(&wet_ramp[..b])
                        {
                            frame[ch] += w * y;
                        }
                    }
                }
            }
        }
        // End-of-callback denormal flush on comb low-pass state.
        for line in &mut self.lines {
            for z in &mut line.lows {
                if z.abs() < DENORMAL {
                    *z = 0.0;
                }
            }
        }
        // Ramped out: nothing rings on once it is back.
        if wet == 0.0 && self.wet > 0.0 {
            self.lines.iter_mut().for_each(Line::clear);
        }
        (self.wet, self.quiet) = (wet, quiet);
    }
}

/// A channel's lines for `rate`.
pub(super) fn lines(rate: u32, channels: usize) -> Vec<Line> {
    let scale = rate as f32 / TUNED_AT;
    let calc_len =
        |base: usize, c: usize| (((base + c * SPREAD) as f32 * scale).round() as usize).max(1);
    (0..channels)
        .map(|c| {
            let mut offset = 0usize;
            let mut min_len = usize::MAX;
            let combs = COMBS.map(|base| {
                let len = calc_len(base, c);
                let span = Span {
                    start: offset,
                    len,
                    at: 0,
                };
                offset += len;
                min_len = min_len.min(len);
                span
            });
            let allpasses = ALLPASSES.map(|base| {
                let len = calc_len(base, c);
                let span = Span {
                    start: offset,
                    len,
                    at: 0,
                };
                offset += len;
                min_len = min_len.min(len);
                span
            });
            Line {
                slab: vec![0.0; offset].into_boxed_slice(),
                combs,
                lows: [0.0; 8],
                allpasses,
                min_len,
            }
        })
        .collect()
}

#[derive(Clone, Copy)]
struct Span {
    start: usize,
    len: usize,
    at: usize,
}

pub(super) struct Line {
    /// All 12 delay buffers (8 combs then 4 allpasses) packed into one slab.
    slab: Box<[f32]>,
    combs: [Span; 8],
    lows: [f32; 8],
    allpasses: [Span; 4],
    min_len: usize,
}

impl Line {
    fn run_block(
        &mut self,
        inputs: &[f32],
        out: &mut [f32],
        feedback: f32,
        damp: f32,
        use_avx2: bool,
    ) -> bool {
        #[cfg(target_arch = "x86_64")]
        if use_avx2 {
            // SAFETY: `use_avx2` comes from `crate::audio::has_avx2_fma()`, proving AVX2+FMA.
            return unsafe { self.run_block_avx2(inputs, out, feedback, damp) };
        }
        let _ = use_avx2;
        self.run_block_scalar(inputs, out, feedback, damp)
    }

    /// 8-wide AVX2+FMA parallel comb bank fused with 4 allpasses over wrap-free delay chunks.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2", enable = "fma")]
    unsafe fn run_block_avx2(
        &mut self,
        inputs: &[f32],
        out: &mut [f32],
        feedback: f32,
        damp: f32,
    ) -> bool {
        #[repr(C, align(32))]
        struct Aligned8([f32; 8]);

        let b = inputs.len();
        assert!(out.len() >= b);
        let mut tmp = Aligned8([0.0; 8]);
        let tmp_ptr = tmp.0.as_mut_ptr();
        let slab = self.slab.as_mut_ptr();
        let inp_base = inputs.as_ptr();
        let out_base = out.as_mut_ptr();

        // SAFETY: caller verified AVX2+FMA; every `span` in `combs`/`allpasses` points into
        // disjoint non-overlapping slices of `self.slab` with `span.at < span.len`; `k` is
        // bounded by `min(span.len - span.at)` and `b - done`, so all pointer offsets stay in
        // bounds; `tmp_ptr` is 32-byte-aligned for 8 floats.
        unsafe {
            let mut v_low = _mm256_loadu_ps(self.lows.as_ptr());
            let v_damp = _mm256_set1_ps(damp);
            let v_feedback = _mm256_set1_ps(feedback);
            let mut chk = 0.0f32;
            let mut done = 0usize;

            while done < b {
                let mut k = b - done;
                for span in &self.combs {
                    k = k.min(span.len - span.at);
                }
                for span in &self.allpasses {
                    k = k.min(span.len - span.at);
                }

                let p0 = slab.add(self.combs[0].start + self.combs[0].at);
                let p1 = slab.add(self.combs[1].start + self.combs[1].at);
                let p2 = slab.add(self.combs[2].start + self.combs[2].at);
                let p3 = slab.add(self.combs[3].start + self.combs[3].at);
                let p4 = slab.add(self.combs[4].start + self.combs[4].at);
                let p5 = slab.add(self.combs[5].start + self.combs[5].at);
                let p6 = slab.add(self.combs[6].start + self.combs[6].at);
                let p7 = slab.add(self.combs[7].start + self.combs[7].at);

                let a0 = slab.add(self.allpasses[0].start + self.allpasses[0].at);
                let a1 = slab.add(self.allpasses[1].start + self.allpasses[1].at);
                let a2 = slab.add(self.allpasses[2].start + self.allpasses[2].at);
                let a3 = slab.add(self.allpasses[3].start + self.allpasses[3].at);

                let inp_ptr = inp_base.add(done);
                let out_ptr = out_base.add(done);

                for i in 0..k {
                    let c0 = *p0.add(i);
                    let c1 = *p1.add(i);
                    let c2 = *p2.add(i);
                    let c3 = *p3.add(i);
                    let c4 = *p4.add(i);
                    let c5 = *p5.add(i);
                    let c6 = *p6.add(i);
                    let c7 = *p7.add(i);

                    let y = _mm256_set_ps(c7, c6, c5, c4, c3, c2, c1, c0);
                    let v_in = _mm256_broadcast_ss(&*inp_ptr.add(i));
                    v_low = _mm256_fmadd_ps(_mm256_sub_ps(v_low, y), v_damp, y);
                    let next = _mm256_fmadd_ps(v_low, v_feedback, v_in);
                    _mm256_store_ps(tmp_ptr, next);

                    *p0.add(i) = *tmp_ptr;
                    *p1.add(i) = *tmp_ptr.add(1);
                    *p2.add(i) = *tmp_ptr.add(2);
                    *p3.add(i) = *tmp_ptr.add(3);
                    *p4.add(i) = *tmp_ptr.add(4);
                    *p5.add(i) = *tmp_ptr.add(5);
                    *p6.add(i) = *tmp_ptr.add(6);
                    *p7.add(i) = *tmp_ptr.add(7);

                    let mut x = ((c0 + c1) + (c2 + c3)) + ((c4 + c5) + (c6 + c7));

                    let h0 = *a0.add(i);
                    *a0.add(i) = x + h0 * 0.5;
                    x = h0 - x;

                    let h1 = *a1.add(i);
                    *a1.add(i) = x + h1 * 0.5;
                    x = h1 - x;

                    let h2 = *a2.add(i);
                    *a2.add(i) = x + h2 * 0.5;
                    x = h2 - x;

                    let h3 = *a3.add(i);
                    *a3.add(i) = x + h3 * 0.5;
                    x = h3 - x;

                    *out_ptr.add(i) = x;
                    chk += x;
                }

                for span in &mut self.combs {
                    let next = span.at + k;
                    span.at = if next == span.len { 0 } else { next };
                }
                for span in &mut self.allpasses {
                    let next = span.at + k;
                    span.at = if next == span.len { 0 } else { next };
                }
                done += k;
            }

            _mm256_storeu_ps(self.lows.as_mut_ptr(), v_low);
            chk.is_finite() && self.lows.iter().all(|z| z.is_finite())
        }
    }

    fn run_block_scalar(
        &mut self,
        inputs: &[f32],
        out: &mut [f32],
        feedback: f32,
        damp: f32,
    ) -> bool {
        let b = inputs.len();
        assert!(out.len() >= b);
        let mut lows = self.lows;
        let mut chk = 0.0f32;
        let mut done = 0usize;
        while done < b {
            let mut k = b - done;
            for span in &self.combs {
                k = k.min(span.len - span.at);
            }
            for span in &self.allpasses {
                k = k.min(span.len - span.at);
            }
            for i in 0..k {
                let inp = inputs[done + i];
                let mut x = 0.0f32;
                for (span, low) in self.combs.iter().zip(&mut lows) {
                    let idx = span.start + span.at + i;
                    let y = self.slab[idx];
                    *low = y + (*low - y) * damp;
                    self.slab[idx] = inp + *low * feedback;
                    x += y;
                }
                for span in &self.allpasses {
                    let idx = span.start + span.at + i;
                    let held = self.slab[idx];
                    self.slab[idx] = x + held * 0.5;
                    x = held - x;
                }
                out[done + i] = x;
                chk += x;
            }
            for span in &mut self.combs {
                let next = span.at + k;
                span.at = if next == span.len { 0 } else { next };
            }
            for span in &mut self.allpasses {
                let next = span.at + k;
                span.at = if next == span.len { 0 } else { next };
            }
            done += k;
        }
        self.lows = lows;
        chk.is_finite() && self.lows.iter().all(|z| z.is_finite())
    }

    fn clear(&mut self) {
        self.slab.fill(0.0);
        self.lows = [0.0; 8];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    /// Seeded white noise at about -10 dBFS, interleaved.
    fn noise(frames: usize, channels: usize) -> Vec<f32> {
        let mut seed = 0x1234_5678u32;
        (0..frames * channels)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 8) as f32 / (1 << 24) as f32 - 0.5
            })
            .collect()
    }

    fn stage(reverb: Reverb, channels: usize) -> Stage {
        let mut stage = Stage::default();
        stage.prepare(RATE, channels);
        let built = (stage.wants_lines(reverb)).map_or_else(Vec::new, |(r, c)| lines(r, c));
        assert!(stage.set(reverb, built).is_empty());
        stage
    }

    fn rms(samples: &[f32]) -> f32 {
        (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
    }

    /// Plays half a second of noise, then silence, and returns how loud the
    /// tail is from half a second to a second after it stops.
    fn tail(stage: &mut Stage, channels: usize) -> f32 {
        let mut samples = noise(RATE as usize / 2, channels);
        samples.resize(samples.len() * 4, 0.0);
        stage.process(&mut samples, RATE, channels, false);
        let second = RATE as usize * channels;
        rms(&samples[second..second * 3 / 2])
    }

    #[test]
    fn off_leaves_the_music_as_it_is() {
        let music = noise(4_800, 2);
        let bits = |s: &[f32]| s.iter().map(|s| s.to_bits()).collect::<Vec<_>>();
        let mut samples = music.clone();
        let mut off = stage(Reverb::Off, 2);
        assert!(
            off.rests(false, true) && off.lines.is_empty(),
            "nothing built"
        );
        off.process(&mut samples, RATE, 2, false);
        assert_eq!(bits(&samples), bits(&music));

        // Turned off while ringing, it ramps out, then rests and lets go.
        let mut room = stage(Reverb::Room, 2);
        room.process(&mut noise(RATE as usize, 2), RATE, 2, false);
        assert!(
            room.set(Reverb::Off, Vec::new()).is_empty(),
            "still ringing"
        );
        assert!(room.retiring());
        room.process(&mut noise(RATE as usize / 10, 2), RATE, 2, false);
        assert!(room.rests(false, true));
        assert!(!room.retire().is_empty() && room.lines.is_empty(), "freed");
        assert!(!room.retiring());
        let mut samples = music.clone();
        room.process(&mut samples, RATE, 2, false);
        assert_eq!(bits(&samples), bits(&music));
    }

    #[test]
    fn each_space_rings_on_the_longer_the_bigger() {
        let [room, hall, cathedral] = [Reverb::Room, Reverb::Hall, Reverb::Cathedral]
            .map(|reverb| tail(&mut stage(reverb, 2), 2));
        assert!(room > 1e-4, "{room}");
        assert!(hall > room * 2.0, "{room} {hall}");
        assert!(cathedral > hall * 2.0, "{hall} {cathedral}");
        // A mono device rings too.
        assert!(tail(&mut stage(Reverb::Room, 1), 1) > 1e-4);
    }

    #[test]
    fn mixes_in_loud_enough_to_hear() {
        for reverb in [Reverb::Room, Reverb::Hall, Reverb::Cathedral] {
            let mut stage = stage(reverb, 2);
            let music = noise(RATE as usize * 2, 2);
            let mut samples = music.clone();
            stage.process(&mut samples, RATE, 2, false);
            let wet: Vec<f32> = samples.iter().zip(&music).map(|(s, m)| s - m).collect();
            // Past its build-up.
            let second = RATE as usize * 2;
            let db = 20.0 * (rms(&wet[second..]) / rms(&music[second..])).log10();
            assert!((-9.0..-5.0).contains(&db), "{reverb:?}: {db} dB");
        }
    }

    #[test]
    fn the_mix_scales_the_space_and_rests_at_none() {
        let wet_db = |mix: f32| {
            let mut stage = stage(Reverb::Hall, 2);
            stage.mix = mix;
            let music = noise(RATE as usize * 2, 2);
            let mut samples = music.clone();
            stage.process(&mut samples, RATE, 2, false);
            let wet: Vec<f32> = samples.iter().zip(&music).map(|(s, m)| s - m).collect();
            let second = RATE as usize * 2;
            20.0 * (rms(&wet[second..]) / rms(&music[second..])).log10()
        };
        let (half, full) = (wet_db(0.5), wet_db(1.0));
        assert!((full - half - 6.02).abs() < 0.01, "{half} {full}");
        assert!((wet_db(0.25) - half + 6.02).abs() < 0.01);

        let mut none = stage(Reverb::Hall, 2);
        none.mix = 0.0;
        assert!(none.rests(false, true), "nothing to run");
    }

    #[test]
    fn changes_space_while_playing() {
        let mut changed = stage(Reverb::Room, 2);
        changed.process(&mut noise(RATE as usize / 4, 2), RATE, 2, false);
        assert!(changed.set(Reverb::Cathedral, Vec::new()).is_empty());
        let room = tail(&mut stage(Reverb::Room, 2), 2);
        assert!(
            tail(&mut changed, 2) > room * 4.0,
            "the cathedral's longer tail"
        );
    }

    #[test]
    fn turning_off_ramps_rather_than_cuts() {
        let ringing = || {
            let mut stage = stage(Reverb::Cathedral, 2);
            stage.process(&mut noise(RATE as usize, 2), RATE, 2, false);
            stage
        };
        let (mut on, mut off) = (ringing(), ringing());
        off.set(Reverb::Off, Vec::new());
        let mut kept = vec![0.0; 4_800 * 2];
        let mut ramped = kept.clone();
        on.process(&mut kept, RATE, 2, false);
        off.process(&mut ramped, RATE, 2, false);
        assert!((ramped[0] / kept[0] - 1.0).abs() < 0.01, "no step down");
        assert!(ramped.iter().zip(&kept).all(|(r, k)| r.abs() <= k.abs()));
        assert!(
            ramped[2_400 * 2..].iter().all(|&s| s == 0.0),
            "out in 50 ms"
        );
    }

    #[test]
    fn a_pause_ramps_out_and_leaves_nothing_to_ring_on_after() {
        let mut stage = stage(Reverb::Hall, 2);
        stage.process(&mut noise(RATE as usize, 2), RATE, 2, false);
        let mut silence = vec![0.0; 4_800 * 2];
        stage.process(&mut silence, RATE, 2, true);
        assert!(stage.rests(true, true), "paused once ramped out");
        assert!(!stage.rests(false, true), "though still on");
        let mut after = vec![0.0; 4_800 * 2];
        stage.process(&mut after, RATE, 2, false);
        assert!(after.iter().all(|&s| s == 0.0), "no tail from before");
    }

    #[test]
    fn closing_for_another_format_ramps_out_first() {
        let mut stage = stage(Reverb::Hall, 2);
        stage.process(&mut noise(RATE as usize, 2), RATE, 2, false);
        assert!(!stage.close(), "still ringing");
        stage.process(&mut vec![0.0; 4_800 * 2], RATE, 2, false);
        assert!(stage.close() && stage.rests(false, true), "ramped out");
    }

    #[test]
    fn rests_once_silence_has_rung_it_out() {
        // Stopped though not paused, as while the next song loads.
        let rung_out = |reverb| {
            let mut stage = stage(reverb, 2);
            stage.process(&mut noise(RATE as usize, 2), RATE, 2, false);
            let mut silence = vec![0.0; RINGS_FOR_SECS * RATE as usize * 2];
            stage.process(&mut silence, RATE, 2, false);
            assert!(!stage.rests(false, false), "ramping out");
            stage.process(&mut vec![0.0; 4_800 * 2], RATE, 2, false);
            assert!(stage.rests(false, false), "rung out");
            stage
        };
        let mut cathedral = rung_out(Reverb::Cathedral);
        assert!(cathedral.close(), "a device may close at once");
        cathedral.closing = false;
        assert_eq!(
            cathedral.set(Reverb::Off, Vec::new()).len(),
            2,
            "freed at once"
        );

        // Music wakes it, the first of it dry while it ramps back in.
        let mut hall = rung_out(Reverb::Hall);
        assert!(!hall.rests(false, true), "music coming in");
        let music = noise(4_800, 2);
        let mut samples = music.clone();
        hall.process(&mut samples, RATE, 2, false);
        assert_eq!(samples, music, "dry at first");
        hall.process(&mut samples, RATE, 2, false);
        assert!(samples != music, "then wet");
    }

    #[test]
    fn release_frees_lines_and_rebuilds_on_reopen() {
        let mut room = stage(Reverb::Room, 2);
        room.process(&mut noise(RATE as usize / 2, 2), RATE, 2, false);
        let freed = room.release();
        assert_eq!(freed.len(), 2);
        assert!(room.lines.is_empty());
        assert_eq!(room.wants_lines(Reverb::Hall), None);

        room.prepare(RATE, 2);
        assert_eq!(room.lines.len(), 2);
        assert!(tail(&mut room, 2) > 1e-4);
    }

    #[test]
    fn avx2_line_matches_scalar_across_wrap_boundaries() {
        if !crate::audio::has_avx2_fma() {
            return;
        }
        let inputs: Vec<f32> = noise(4_096, 1).into_iter().map(|s| s * INPUT).collect();
        let mut line_s = lines(RATE, 1).pop().unwrap();
        let mut line_v = lines(RATE, 1).pop().unwrap();
        let (feedback, damp, _) = Reverb::Hall.tuning().unwrap();
        let mut out_s = vec![0.0f32; BLOCK];
        let mut out_v = vec![0.0f32; BLOCK];
        for chunk in inputs.chunks(BLOCK) {
            let n = chunk.len();
            assert!(line_s.run_block(chunk, &mut out_s[..n], feedback, damp, false));
            assert!(line_v.run_block(chunk, &mut out_v[..n], feedback, damp, true));
            for (i, (&s, &v)) in out_s[..n].iter().zip(&out_v[..n]).enumerate() {
                assert!(
                    (s - v).abs() < 1e-5,
                    "reverb mismatch idx={i}: scalar={s} avx2={v}"
                );
            }
        }
    }
}
