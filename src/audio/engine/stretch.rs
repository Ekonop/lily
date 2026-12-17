//! Automix's variable-speed time-stretcher: piecewise-linear speed curve,
//! fixed-grid onset detector, and identity-phase-locking phase vocoder.

use std::{f64::consts::TAU, ops::RangeInclusive, sync::LazyLock};

use super::{fft::RealFft, periodic_hann};

/// A curve point: frames played from the stretch's start, and song frames per frame played.
pub type Point = (f64, f64);

/// Plenty for Automix's curves, which have 2 or 3 points.
const MAX_POINTS: usize = 8;

/// Piecewise-linear tempo curve held outside its endpoints, keeping pitch fixed.
/// Stored inline, so dropping one in the audio callback never frees memory.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Stretch {
    len: usize,
    frames: [f64; MAX_POINTS],
    speeds: [f64; MAX_POINTS],
    songs: [f64; MAX_POINTS],
    slopes: [f64; MAX_POINTS],
}

impl Stretch {
    /// `None` unless 1 to `MAX_POINTS` frames rise from 0 with speeds in `0.7..=1.3`
    /// (past which vocoding smears).
    pub(crate) fn new(points: &[Point]) -> Option<Self> {
        let first = *points.first()?;
        let n = points.len();
        if n > MAX_POINTS
            || first.0 < 0.0
            || !points
                .iter()
                .all(|&(frame, speed)| frame.is_finite() && (0.7..=1.3).contains(&speed))
        {
            return None;
        }
        let mut frames = [0.0; MAX_POINTS];
        let mut speeds = [0.0; MAX_POINTS];
        let mut songs = [0.0; MAX_POINTS];
        let mut slopes = [0.0; MAX_POINTS];
        frames[0] = Self::on_grid(first.0);
        speeds[0] = first.1;
        songs[0] = Self::on_grid(frames[0] * speeds[0]);
        if !frames[0].is_finite() || !songs[0].is_finite() {
            return None;
        }
        for i in 1..n {
            frames[i] = Self::on_grid(points[i].0);
            speeds[i] = points[i].1;
            let span = frames[i] - frames[i - 1];
            if !frames[i].is_finite() || span <= 0.0 {
                return None;
            }
            songs[i] = Self::on_grid(songs[i - 1] + span * (speeds[i - 1] + speeds[i]) / 2.0);
            if !songs[i].is_finite() {
                return None;
            }
            slopes[i - 1] = (speeds[i] - speeds[i - 1]) / span;
        }
        Some(Self {
            len: n,
            frames,
            speeds,
            songs,
            slopes,
        })
    }

    fn slices(&self) -> (&[f64], &[f64], &[f64], &[f64]) {
        let n = self.len;
        (
            &self.frames[..n],
            &self.speeds[..n],
            &self.songs[..n],
            &self.slopes[..n],
        )
    }

    /// Snaps to a 2^-20 frame grid so played and song frames keep an exact offset at speed 1.
    fn on_grid(x: f64) -> f64 {
        (x * 1_048_576.0).round() / 1_048_576.0
    }

    /// Song frames heard over the first `t` played frames.
    pub(crate) fn song_frames(&self, t: f64) -> f64 {
        let (frames, speeds, songs, slopes) = self.slices();
        let i = Self::segment(frames, t);
        let d = t - frames[i];
        if d <= 0.0 {
            songs[i] + speeds[i] * d
        } else {
            songs[i] + d * (speeds[i] + slopes[i] * d / 2.0)
        }
    }

    /// Played frames elapsed by the time `s` song frames are heard.
    pub(crate) fn played_frames(&self, s: f64) -> f64 {
        let (frames, speeds, songs, slopes) = self.slices();
        let i = Self::segment(songs, s);
        let d = s - songs[i];
        if d <= 0.0 {
            frames[i] + d / speeds[i]
        } else {
            // Numerically stable quadratic root that stays exact when `slopes[i] == 0`.
            frames[i] + 2.0 * d / (speeds[i] + (speeds[i] * speeds[i] + 2.0 * slopes[i] * d).sqrt())
        }
    }

    /// Nearest integer frame with halves rounded up, so positions never flip sides at 0.
    pub(crate) fn nearest(x: f64) -> isize {
        (x + 0.5).floor() as isize
    }

    /// Song frame heard `played` frames in, rounded as the vocoder reads at speed 1.
    pub(crate) fn song_at(&self, played: isize) -> isize {
        Self::nearest(self.song_frames(played as f64))
    }

    /// True when speed stays 1 over the hop starting at `played`, within rounding.
    pub(crate) fn unity(&self, played: isize) -> bool {
        (self.song_frames((played + VOCODER_HOP as isize) as f64)
            - self.song_frames(played as f64)
            - VOCODER_HOP as f64)
            .abs()
            < 1e-6
    }

    /// Last point at or before `x`, or index 0.
    fn segment(points: &[f64], x: f64) -> usize {
        let (mut low, mut high) = (0, points.len());
        while high - low > 1 {
            let mid = (low + high) / 2;
            if points[mid] <= x {
                low = mid;
            } else {
                high = mid;
            }
        }
        low
    }
}

/// Sliding planar stereo input buffer, returning silence before frame 0 and past `end`.
struct Input {
    left: Vec<f32>,
    right: Vec<f32>,
    /// Fed one channel, copied to both, so analysis can skip the right's FFTs.
    mono: bool,
    start: usize,
    kept: isize,
    end: isize,
}

impl Input {
    fn new(capacity: usize) -> Self {
        Self {
            left: vec![0.0; capacity],
            right: vec![0.0; capacity],
            mono: false,
            start: 0,
            kept: 0,
            end: 0,
        }
    }

    #[cfg(test)]
    fn append_planar(&mut self, left: &[f32], right: &[f32]) {
        let count = left.len().min(right.len());
        if count == 0 {
            return;
        }
        self.reserve_for(count);
        let held = (self.end - self.kept) as usize;
        let dst = self.start + held;
        self.left[dst..dst + count].copy_from_slice(&left[..count]);
        self.right[dst..dst + count].copy_from_slice(&right[..count]);
        self.end += count as isize;
    }

    fn append_interleaved(&mut self, samples: &[f32], channels: usize) {
        if samples.is_empty() || channels == 0 {
            return;
        }
        let count = samples.len() / channels;
        if count == 0 {
            return;
        }
        self.reserve_for(count);
        let held = (self.end - self.kept) as usize;
        let dst = self.start + held;
        self.mono = channels == 1;
        if channels == 1 {
            self.left[dst..dst + count].copy_from_slice(&samples[..count]);
            self.right[dst..dst + count].copy_from_slice(&samples[..count]);
        } else {
            for (i, frame) in samples.chunks_exact(channels).take(count).enumerate() {
                self.left[dst + i] = frame[0];
                self.right[dst + i] = frame[1];
            }
        }
        self.end += count as isize;
    }

    fn reserve_for(&mut self, count: usize) {
        let held = (self.end - self.kept) as usize;
        let cap = self.left.len();
        if self.start + held + count > cap {
            if held + count > cap {
                let size = (2 * cap).max(held + count);
                self.left.copy_within(self.start..self.start + held, 0);
                self.right.copy_within(self.start..self.start + held, 0);
                self.left.resize(size, 0.0);
                self.right.resize(size, 0.0);
            } else {
                self.left.copy_within(self.start..self.start + held, 0);
                self.right.copy_within(self.start..self.start + held, 0);
            }
            self.start = 0;
        }
    }

    /// Drops frames before `frame` that no future read can touch.
    fn drop_before(&mut self, frame: isize) {
        let dropped = (frame - self.kept).max(0).min(self.end - self.kept);
        self.start += dropped as usize;
        self.kept += dropped;
    }

    /// Reads `out_left.len()` frames starting at `frame`, zero-filled out of range.
    fn read(&self, frame: isize, out_left: &mut [f32], out_right: &mut [f32]) {
        let count = out_left.len();
        debug_assert_eq!(out_right.len(), count);
        let stop = frame + count as isize;
        debug_assert!(
            self.kept == 0 || frame >= self.kept || stop <= 0,
            "dropped frames read: frame={frame} kept={} stop={stop}",
            self.kept
        );
        let low = frame.max(self.kept).min(stop);
        let high = stop.min(self.end).max(low);
        let before = (low - frame) as usize;
        let len = (high - low) as usize;
        out_left[..before].fill(0.0);
        out_right[..before].fill(0.0);
        if len > 0 {
            let src = self.start + (low - self.kept) as usize;
            out_left[before..before + len].copy_from_slice(&self.left[src..src + len]);
            out_right[before..before + len].copy_from_slice(&self.right[src..src + len]);
        }
        out_left[before + len..].fill(0.0);
        out_right[before + len..].fill(0.0);
    }
}

static ONSET_WINDOW: LazyLock<[f32; Onsets::SIZE]> =
    LazyLock::new(|| std::array::from_fn(|n| periodic_hann(n, Onsets::SIZE, 1.0)));

/// Fixed-grid onset tracker running ahead of the vocoder so onsets stay chunk-independent.
struct Onsets {
    reach: usize,
    /// About 1,500 Hz, ignoring low-end beatings and steady bass notes.
    lowest_bin: usize,
    fft: &'static RealFft,
    window: &'static [f32; Self::SIZE],
    left: [f32; Self::SPAN + 1],
    right: [f32; Self::SPAN + 1],
    real: [f32; Self::HALF],
    imag: [f32; Self::HALF],
    level: [f32; Self::HALF],
    previous: [f32; Self::HALF],
    flux: [f32; Self::RING],
    found: [isize; Self::CAPACITY],
    first: isize,
    analysed: isize,
    decided: isize,
    head: usize,
    count: usize,
}

impl Onsets {
    const SIZE: usize = 512;
    const HALF: usize = Self::SIZE / 2;
    const HOP: usize = 128;
    const RING: usize = 128;
    const CAPACITY: usize = 64;
    const STEP: usize = 64;
    const FINE_STEP: usize = 16;
    const SPAN: usize = Self::SIZE + 2 * Self::STEP;
    const THRESHOLD: f32 = 2.0;

    fn new(rate: f64) -> Self {
        let reach = Self::reach_for(rate);
        let lowest_bin =
            ((1_500.0 * Self::SIZE as f64 / rate).round() as usize).clamp(1, Self::HALF - 1);
        Self {
            reach,
            lowest_bin,
            fft: RealFft::shared(Self::SIZE),
            window: &*ONSET_WINDOW,
            left: [0.0; Self::SPAN + 1],
            right: [0.0; Self::SPAN + 1],
            real: [0.0; Self::HALF],
            imag: [0.0; Self::HALF],
            level: [0.0; Self::HALF],
            previous: [0.0; Self::HALF],
            flux: [0.0; Self::RING],
            found: [0; Self::CAPACITY],
            first: 0,
            analysed: 0,
            decided: 0,
            head: 0,
            count: 0,
        }
    }

    /// About 50 ms of hops up to 160 kHz, capped by the ring buffer.
    fn reach_for(rate: f64) -> usize {
        ((0.05 * rate / Self::HOP as f64).round() as usize).min(Self::RING / 2 - 1)
    }

    fn lookahead(&self) -> usize {
        Self::SIZE + self.reach * Self::HOP
    }

    fn span(rate: f64) -> usize {
        3 * Self::SIZE + 2 * Self::HOP + 3 * Self::reach_for(rate) * Self::HOP
    }

    /// Starts afresh so every onset after `frame` matches a tracker run from the start.
    fn restart(&mut self, after: isize) {
        self.first = self.start_hop(after);
        self.analysed = self.first;
        self.decided = self.first + self.reach as isize + 1;
        self.head = 0;
        self.count = 0;
    }

    fn earliest(&self, after: isize) -> isize {
        self.start_hop(after) * Self::HOP as isize - Self::HALF as isize
    }

    fn start_hop(&self, after: isize) -> isize {
        ((after - Self::SIZE as isize) as f64 / Self::HOP as f64).floor() as isize
            - 2 * self.reach as isize
    }

    fn get(&self, index: usize) -> isize {
        self.found[(self.head + index) % Self::CAPACITY]
    }

    /// Advances until every onset at or before `frame` is decided.
    fn advance(&mut self, frame: isize, input: &Input) {
        while self.decided * Self::HOP as isize - Self::HALF as isize <= frame {
            while self.analysed <= self.decided + self.reach as isize {
                self.analyse(self.analysed, input);
                self.analysed += 1;
            }
            self.decide(self.decided, input);
            self.decided += 1;
        }
    }

    fn discard(&mut self, before: isize) {
        while self.count > 0 && self.found[self.head] < before {
            self.head = (self.head + 1) % Self::CAPACITY;
            self.count -= 1;
        }
    }

    fn analyse(&mut self, t: isize, input: &Input) {
        input.read(
            t * Self::HOP as isize - Self::HALF as isize,
            &mut self.left[..Self::SIZE],
            &mut self.right[..Self::SIZE],
        );

        for (x, &w) in self.left[..Self::SIZE].iter_mut().zip(self.window) {
            *x *= w;
        }
        self.fft
            .forward(&self.left[..Self::SIZE], &mut self.real, &mut self.imag);
        let lo = self.lowest_bin;
        // 200/N matches vDSP's 2x forward scale with 100/N.
        let scale = 200.0 / Self::SIZE as f32;
        let mut rise = 0.0f32;
        let count_rise = t > self.first;
        if input.mono {
            let mono_scale = 2.0 * scale;
            for ((&r, &i), prev) in self.real[lo..Self::HALF]
                .iter()
                .zip(&self.imag[lo..Self::HALF])
                .zip(&mut self.previous[lo..Self::HALF])
            {
                let lvl = ((r * r + i * i).sqrt() * mono_scale).ln_1p();
                if count_rise {
                    rise += (lvl - *prev).max(0.0);
                }
                *prev = lvl;
            }
        } else {
            for ((dst, &r), &i) in self.level[lo..Self::HALF]
                .iter_mut()
                .zip(&self.real[lo..Self::HALF])
                .zip(&self.imag[lo..Self::HALF])
            {
                *dst = (r * r + i * i).sqrt();
            }
            for (x, &w) in self.right[..Self::SIZE].iter_mut().zip(self.window) {
                *x *= w;
            }
            self.fft
                .forward(&self.right[..Self::SIZE], &mut self.real, &mut self.imag);
            for (((&left_mag, &r), &i), prev) in self.level[lo..Self::HALF]
                .iter()
                .zip(&self.real[lo..Self::HALF])
                .zip(&self.imag[lo..Self::HALF])
                .zip(&mut self.previous[lo..Self::HALF])
            {
                let right_mag = (r * r + i * i).sqrt();
                let lvl = ((left_mag + right_mag) * scale).ln_1p();
                if count_rise {
                    rise += (lvl - *prev).max(0.0);
                }
                *prev = lvl;
            }
        }
        self.flux[(t as usize) & (Self::RING - 1)] = rise;
    }

    fn decide(&mut self, t: isize, input: &Input) {
        let mask = Self::RING - 1;
        let value = self.flux[(t as usize) & mask];
        if value <= Self::THRESHOLD {
            return;
        }
        let reach = self.reach as isize;
        for j in 1..=reach {
            if self.flux[((t - j) as usize) & mask] >= value
                || self.flux[((t + j) as usize) & mask] > value
            {
                return;
            }
        }
        let mut total = 0.0f32;
        for j in -reach..=reach {
            total += self.flux[((t + j) as usize) & mask];
        }
        if value * (2 * self.reach + 1) as f32 <= 1.5 * total {
            return;
        }
        let onset = self.attack(t * Self::HOP as isize, input);
        self.append(onset);
    }

    /// Pinpoints the frame where first-difference energy jumps sharpest inside the window.
    fn attack(&mut self, centre: isize, input: &Input) -> isize {
        let s = Self::STEP;
        let span = Self::SPAN;
        let start = centre - (Self::HALF + s + 1) as isize;
        input.read(
            start,
            &mut self.left[..span + 1],
            &mut self.right[..span + 1],
        );

        let mut prefix = [0.0f64; Self::SPAN + 1];
        let mut total = 0.0f64;
        for i in 0..span {
            let dl = self.left[i + 1] - self.left[i];
            let dr = self.right[i + 1] - self.right[i];
            total += f64::from(dl * dl + dr * dr);
            prefix[i + 1] = total;
        }
        let (mut best, mut best_score) = (s, f64::NEG_INFINITY);
        for i in s..=(span - s) {
            let score = (prefix[i + s] - prefix[i]) - (prefix[i] - prefix[i - s]);
            if score > best_score {
                best_score = score;
                best = i;
            }
        }

        // Refine with a 16-frame ratio so short bursts don't flatten out.
        let f = Self::FINE_STEP;
        let floor = 0.01 * total * f as f64 / span as f64 + f64::from(f32::MIN_POSITIVE);
        let (mut fine, mut fine_score) = (best, f64::NEG_INFINITY);
        for i in f.max(best - s)..=(span - f).min(best + s) {
            let after = prefix[i + f] - prefix[i];
            let before = prefix[i] - prefix[i - f];
            let score = (after + floor) / (before + floor);
            if score > fine_score {
                fine_score = score;
                fine = i;
            }
        }
        start + 1 + fine as isize
    }

    fn append(&mut self, onset: isize) {
        if self.count == Self::CAPACITY {
            self.head = (self.head + 1) % Self::CAPACITY;
            self.count -= 1;
        }
        self.found[(self.head + self.count) % Self::CAPACITY] = onset;
        self.count += 1;
    }
}

pub(crate) const VOCODER_HOP: usize = 512;
const VOCODER_SIZE: usize = 2_048;
const VOCODER_HALF: usize = VOCODER_SIZE / 2;
const VOCODER_EASE: usize = 4;
const SETTLE_FRAMES: usize = 16;
// Leave a full synthesis window for the last rotated phases to drain.
pub(super) const SETTLE_LENGTH: usize = SETTLE_FRAMES * VOCODER_HOP + VOCODER_SIZE;
const VOCODER_REACH: usize = VOCODER_HALF + VOCODER_HOP * (1 + VOCODER_EASE);
const TRANSIENT_RISE: f32 = 4.0;
/// Steeper rise needed below `reset_bin` so kicks reset while sustained bass stays smooth.
const BASS_TRANSIENT_RISE: f32 = 16.0;
/// Matches vDSP's `1e-18` threshold after accounting for vDSP's 2x magnitude (4x power).
const PEAK_FLOOR: f32 = 2.5e-19;

static VOCODER_WINDOW: LazyLock<[f32; VOCODER_SIZE]> =
    LazyLock::new(|| std::array::from_fn(|n| periodic_hann(n, VOCODER_SIZE, 1.0)));

/// Squared periodic Hann at 4x overlap sums to 1.5; our IFFT is already normalised.
static VOCODER_SYNTHESIS: LazyLock<[f32; VOCODER_SIZE]> = LazyLock::new(|| {
    let scale = 1.0 / ((VOCODER_SIZE / VOCODER_HOP) as f32 * 3.0 / 8.0);
    let win = &*VOCODER_WINDOW;
    std::array::from_fn(|n| win[n] * scale)
});

struct Spectra {
    left_re: Vec<f32>,
    left_im: Vec<f32>,
    right_re: Vec<f32>,
    right_im: Vec<f32>,
}

impl Spectra {
    fn new() -> Self {
        Self {
            left_re: vec![0.0; VOCODER_HALF],
            left_im: vec![0.0; VOCODER_HALF],
            right_re: vec![0.0; VOCODER_HALF],
            right_im: vec![0.0; VOCODER_HALF],
        }
    }
}

/// Phase vocoder with identity phase locking, transient-preserving onset locks, and dry bypass.
struct Vocoder {
    curve: Stretch,
    onsets: Onsets,
    fft: &'static RealFft,
    /// Peak regions below ~150 Hz keep their phase across onset resets so bass stays smooth.
    reset_bin: usize,
    window: &'static [f32; VOCODER_SIZE],
    synthesis: &'static [f32; VOCODER_SIZE],
    frame_left: Vec<f32>,
    frame_right: Vec<f32>,
    rot_re: Vec<f32>,
    rot_im: Vec<f32>,
    scratch_re: Vec<f32>,
    scratch_im: Vec<f32>,
    current: Spectra,
    last: Spectra,
    other: Spectra,
    theta: Vec<f32>,
    cosine: Vec<f32>,
    sine: Vec<f32>,
    power: Vec<f32>,
    after_power: Vec<f32>,
    peak_theta: Vec<f32>,
    peaks: Vec<usize>,
    sum_left: Vec<f32>,
    sum_right: Vec<f32>,
    dry: bool,
    /// First played frame read dry after settling, so buffered wet frames still drain first.
    dry_from: Option<isize>,
    next: isize,
    frame: isize,
    discards: usize,
    primed: bool,
    phases_clear: bool,
    settle_left: usize,
    last_analysis: isize,
    last_lock: Option<isize>,
    clean_since: Option<isize>,
}

impl Vocoder {
    fn new(curve: Stretch, rate: f64) -> Self {
        let reset_bin = ((150.0 * VOCODER_SIZE as f64 / rate).ceil() as usize).min(VOCODER_HALF);
        Self {
            curve,
            onsets: Onsets::new(rate),
            fft: RealFft::shared(VOCODER_SIZE),
            reset_bin,
            window: &*VOCODER_WINDOW,
            synthesis: &*VOCODER_SYNTHESIS,
            frame_left: vec![0.0; VOCODER_SIZE],
            frame_right: vec![0.0; VOCODER_SIZE],
            rot_re: vec![0.0; VOCODER_HALF],
            rot_im: vec![0.0; VOCODER_HALF],
            scratch_re: vec![0.0; VOCODER_HALF],
            scratch_im: vec![0.0; VOCODER_HALF],
            current: Spectra::new(),
            last: Spectra::new(),
            other: Spectra::new(),
            theta: vec![0.0; VOCODER_HALF],
            cosine: vec![0.0; VOCODER_HALF],
            sine: vec![0.0; VOCODER_HALF],
            power: vec![0.0; VOCODER_HALF],
            after_power: vec![0.0; VOCODER_HALF],
            peak_theta: vec![0.0; VOCODER_HALF],
            peaks: vec![0; VOCODER_HALF],
            sum_left: vec![0.0; VOCODER_SIZE],
            sum_right: vec![0.0; VOCODER_SIZE],
            dry: true,
            dry_from: None,
            next: 0,
            frame: 0,
            discards: 0,
            primed: false,
            phases_clear: true,
            settle_left: 0,
            last_analysis: 0,
            last_lock: None,
            clean_since: None,
        }
    }

    /// Input frame bound every read in the next step lies strictly below.
    fn needs(&self) -> isize {
        if self.dry && !self.stretched(self.next) {
            return self.curve.song_at(self.next) + VOCODER_HOP as isize;
        }
        let y = if self.dry {
            self.next - VOCODER_HOP as isize
        } else {
            self.frame * VOCODER_HOP as isize
        };
        self.curve.song_at(y + VOCODER_REACH as isize)
            + VOCODER_HALF as isize
            + self.onsets.lookahead() as isize
    }

    fn held(rate: f64) -> usize {
        (1.3 * (4 * VOCODER_HOP + 2 * VOCODER_REACH) as f64).ceil() as usize
            + VOCODER_HALF
            + VOCODER_SIZE
            + Onsets::span(rate)
    }

    /// Renders the next `VOCODER_HOP` frames into `(out_l, out_r)`, or primes; true if written.
    fn step(&mut self, input: &mut Input, out_l: &mut [f32], out_r: &mut [f32]) -> bool {
        input.drop_before(self.oldest());
        if self.dry {
            if !self.stretched(self.next) {
                input.read(
                    self.curve.song_at(self.next),
                    &mut out_l[..VOCODER_HOP],
                    &mut out_r[..VOCODER_HOP],
                );
                self.next += VOCODER_HOP as isize;
                return true;
            }
            self.restart();
        }
        let y = self.frame * VOCODER_HOP as isize;
        self.add_frame(y, input);
        self.frame += 1;
        let keep = self.discards == 0;
        let right = if input.mono {
            &self.sum_left
        } else {
            &self.sum_right
        };
        if keep {
            out_l[..VOCODER_HOP].copy_from_slice(&self.sum_left[..VOCODER_HOP]);
            out_r[..VOCODER_HOP].copy_from_slice(&right[..VOCODER_HOP]);
            self.next += VOCODER_HOP as isize;
        } else {
            self.discards -= 1;
        }
        shift_hop(&mut self.sum_left);
        if !input.mono {
            shift_hop(&mut self.sum_right);
        }
        if keep
            && let Some(clean_since) = self.clean_since
            && clean_since <= self.next - VOCODER_HOP as isize
            && !self.stretched(self.next)
        {
            self.dry = true;
            self.dry_from = Some(self.next);
        }
        keep
    }

    /// Primes from one hop before `next` so output matches a vocoder that never idled.
    fn restart(&mut self) {
        let y = self.next - VOCODER_HOP as isize;
        self.frame = y / VOCODER_HOP as isize;
        self.discards = VOCODER_SIZE / VOCODER_HOP - 1;
        self.dry = false;
        self.dry_from = None;
        self.primed = false;
        self.clean_since = None;
        self.last_lock = None;
        self.onsets
            .restart(self.curve.song_at(y - VOCODER_REACH as isize) - 1);
    }

    fn oldest(&self) -> isize {
        let back = self
            .curve
            .song_at(self.next - VOCODER_HOP as isize - VOCODER_REACH as isize);
        self.onsets
            .earliest(back - 1)
            .min(back - VOCODER_SIZE as isize)
    }

    fn stretched(&self, b: isize) -> bool {
        let mut y = b - VOCODER_HOP as isize;
        let stop = b + VOCODER_HALF as isize;
        while y <= stop {
            if !self.curve.unity(y) {
                return true;
            }
            y += VOCODER_HOP as isize;
        }
        false
    }

    fn add_frame(&mut self, y: isize, input: &Input) {
        let nominal = self.curve.song_frames(y as f64);
        self.onsets.advance(
            self.curve.song_at(y + VOCODER_REACH as isize) + VOCODER_HALF as isize,
            input,
        );
        self.onsets
            .discard(self.curve.song_at(y - VOCODER_REACH as isize) - VOCODER_HALF as isize);
        let at_one = self.curve.unity(y);
        let (analysis, lock) = if at_one {
            (Stretch::nearest(nominal), None)
        } else {
            self.analysis_frame(y, nominal)
        };
        let advance = analysis - self.last_analysis;
        load_spectra(
            self.fft,
            self.window,
            &mut self.frame_left,
            &mut self.frame_right,
            &mut self.current,
            analysis - VOCODER_HALF as isize,
            input,
        );
        if self.primed {
            if advance != VOCODER_HOP as isize {
                self.propagate(advance, analysis, input);
                self.phases_clear = false;
                self.settle_left = 0;
            }
            if at_one {
                if !self.phases_clear {
                    self.settle();
                }
            } else {
                self.settle_left = 0;
                if !self.phases_clear
                    && let Some(lock) = lock
                    && Some(lock) != self.last_lock
                {
                    self.reset_transient_regions(lock, input);
                }
            }
        }
        self.primed = true;
        self.last_analysis = analysis;
        self.last_lock = lock;
        self.clean_since = if at_one && self.phases_clear {
            Some(self.clean_since.unwrap_or(y))
        } else {
            None
        };
        std::mem::swap(&mut self.current, &mut self.last);
        if !self.phases_clear {
            let mut prev_t = f32::NAN;
            let mut prev_s = 0.0f32;
            let mut prev_c = 1.0f32;
            for ((&t, s), c) in self.theta[1..VOCODER_HALF]
                .iter()
                .zip(&mut self.sine[1..VOCODER_HALF])
                .zip(&mut self.cosine[1..VOCODER_HALF])
            {
                if t == 0.0 {
                    *s = 0.0;
                    *c = 1.0;
                } else if t == prev_t {
                    *s = prev_s;
                    *c = prev_c;
                } else {
                    (prev_s, prev_c) = t.sin_cos();
                    prev_t = t;
                    *s = prev_s;
                    *c = prev_c;
                }
            }
        }
        synthesise_channel(
            self.fft,
            self.synthesis,
            self.phases_clear,
            &self.cosine,
            &self.sine,
            &self.last.left_re,
            &self.last.left_im,
            &mut self.rot_re,
            &mut self.rot_im,
            &mut self.scratch_re,
            &mut self.scratch_im,
            &mut self.frame_left,
            &mut self.sum_left,
        );
        // Mono's right would only repeat the left; `step` copies it instead.
        if input.mono {
            return;
        }
        synthesise_channel(
            self.fft,
            self.synthesis,
            self.phases_clear,
            &self.cosine,
            &self.sine,
            &self.last.right_re,
            &self.last.right_im,
            &mut self.rot_re,
            &mut self.rot_im,
            &mut self.scratch_re,
            &mut self.scratch_im,
            &mut self.frame_right,
            &mut self.sum_right,
        );
    }

    /// Winds phase offsets linearly back to zero so dry bypass rejoins smoothly.
    fn settle(&mut self) {
        if self.settle_left == 0 {
            self.settle_left = SETTLE_FRAMES;
        }
        self.settle_left -= 1;
        if self.settle_left == 0 {
            self.theta.fill(0.0);
            self.phases_clear = true;
        } else {
            let scale = self.settle_left as f32 / (self.settle_left + 1) as f32;
            for t in &mut self.theta {
                *t *= scale;
            }
        }
    }

    /// Picks the analysis frame for `y`, locking onto nearby onsets and easing outside locks.
    fn analysis_frame(&self, y: isize, nominal: f64) -> (isize, Option<isize>) {
        let core = (VOCODER_HALF + VOCODER_HOP) as f64;
        let ease = VOCODER_REACH as f64 - core;
        let mut best: Option<(isize, isize)> = None;
        let mut nearest = VOCODER_REACH as f64;
        for i in 0..self.onsets.count {
            let x = self.onsets.get(i);
            let landing = self.curve.played_frames(x as f64);
            let distance = (y as f64 - landing).abs();
            if distance < nearest {
                nearest = distance;
                best = Some((x, x - Stretch::nearest(landing)));
            }
        }
        let Some((onset, offset)) = best else {
            return (Stretch::nearest(nominal), None);
        };
        if nearest < core {
            return (y + offset, Some(onset));
        }
        let weight = 1.0 - (nearest - core) / ease;
        (
            Stretch::nearest(nominal + weight * ((y + offset) as f64 - nominal)),
            None,
        )
    }

    /// Zeroes phase turns for peak regions whose power spikes across `onset`, keeping sustained lows intact.
    fn reset_transient_regions(&mut self, onset: isize, input: &Input) {
        load_spectra(
            self.fft,
            self.window,
            &mut self.frame_left,
            &mut self.frame_right,
            &mut self.other,
            onset - VOCODER_SIZE as isize,
            input,
        );
        stereo_power(&self.other, &mut self.power);
        load_spectra(
            self.fft,
            self.window,
            &mut self.frame_left,
            &mut self.frame_right,
            &mut self.other,
            onset - (3 * VOCODER_SIZE / 8) as isize,
            input,
        );
        stereo_power(&self.other, &mut self.after_power);
        // Reset bass only on a sharp low-end attack out of quiet, leaving sustained bass continuous.
        reset_if_transient(
            &mut self.theta,
            &self.power,
            &self.after_power,
            1,
            self.reset_bin,
            BASS_TRANSIENT_RISE,
        );
        // Split regions from the attack spectrum already in `after_power` instead of pre-onset.
        let count = find_peaks(&self.after_power, &mut self.peaks);
        let mut start = self.reset_bin;
        for i in 0..count.max(1) {
            if i + 1 < count && self.peaks[i + 1] <= self.reset_bin {
                continue;
            }
            let end = region_end(i, count, &self.peaks, &self.after_power);
            if end > start {
                reset_if_transient(
                    &mut self.theta,
                    &self.power,
                    &self.after_power,
                    start,
                    end,
                    TRANSIENT_RISE,
                );
                start = end;
            }
        }
    }

    /// Identity phase locking: rotates each peak region by its unwrapped frequency shift.
    fn propagate(&mut self, advance: isize, analysis: isize, input: &Input) {
        // Only a forward advance up to half a window avoids phase aliasing; else read from a hop back.
        let direct = advance >= (VOCODER_HOP / 4) as isize && advance <= VOCODER_HALF as isize;
        stereo_power(&self.current, &mut self.power);
        let count = find_peaks(&self.power, &mut self.peaks);
        if direct {
            let stretch = VOCODER_HOP as f64 / advance as f64 - 1.0;
            let bin_turn = TAU * advance as f64 / VOCODER_SIZE as f64;
            for i in 0..count {
                let k = self.peaks[i];
                let expected = bin_turn * k as f64;
                let dphi = turn(k, &self.current, &self.last, &self.current);
                let unwrapped = expected + principal(dphi - expected);
                self.peak_theta[i] =
                    principal(f64::from(self.theta[k]) + unwrapped * stretch) as f32;
            }
        } else {
            load_spectra(
                self.fft,
                self.window,
                &mut self.frame_left,
                &mut self.frame_right,
                &mut self.other,
                analysis - VOCODER_HOP as isize - VOCODER_HALF as isize,
                input,
            );
            for i in 0..count {
                let k = self.peaks[i];
                let dphi = turn(k, &self.current, &self.other, &self.last);
                self.peak_theta[i] = principal(f64::from(self.theta[k]) + dphi) as f32;
            }
        }
        let mut start = 1usize;
        for i in 0..count {
            let end = region_end(i, count, &self.peaks, &self.power);
            self.theta[start..end].fill(self.peak_theta[i]);
            start = end;
        }
    }
}

fn reset_if_transient(
    theta: &mut [f32],
    power: &[f32],
    after_power: &[f32],
    low: usize,
    end: usize,
    rise: f32,
) {
    if end <= low {
        return;
    }
    let (b_chunks, b_rem) = power[low..end].as_chunks::<4>();
    let (a_chunks, a_rem) = after_power[low..end].as_chunks::<4>();
    let mut vb = [0.0f32; 4];
    let mut va = [0.0f32; 4];
    for (bc, ac) in b_chunks.iter().zip(a_chunks) {
        for lane in 0..4 {
            vb[lane] += bc[lane];
            va[lane] += ac[lane];
        }
    }
    let mut before = (vb[0] + vb[1]) + (vb[2] + vb[3]);
    let mut after = (va[0] + va[1]) + (va[2] + va[3]);
    for (&b, &a) in b_rem.iter().zip(a_rem) {
        before += b;
        after += a;
    }
    if after > rise * before {
        theta[low..end].fill(0.0);
    }
}

fn shift_hop(sum: &mut [f32]) {
    sum.copy_within(VOCODER_HOP..VOCODER_SIZE, 0);
    sum[VOCODER_SIZE - VOCODER_HOP..].fill(0.0);
}

fn load_spectra(
    fft: &RealFft,
    window: &[f32],
    frame_left: &mut [f32],
    frame_right: &mut [f32],
    spectra: &mut Spectra,
    start: isize,
    input: &Input,
) {
    input.read(start, frame_left, frame_right);
    for (x, &w) in frame_left.iter_mut().zip(window) {
        *x *= w;
    }
    fft.forward(frame_left, &mut spectra.left_re, &mut spectra.left_im);
    if input.mono {
        spectra.right_re.copy_from_slice(&spectra.left_re);
        spectra.right_im.copy_from_slice(&spectra.left_im);
        return;
    }
    for (x, &w) in frame_right.iter_mut().zip(window) {
        *x *= w;
    }
    fft.forward(frame_right, &mut spectra.right_re, &mut spectra.right_im);
}

fn stereo_power(spectra: &Spectra, out: &mut [f32]) {
    for ((((&lr, &li), &rr), &ri), power) in spectra.left_re[..VOCODER_HALF]
        .iter()
        .zip(&spectra.left_im[..VOCODER_HALF])
        .zip(&spectra.right_re[..VOCODER_HALF])
        .zip(&spectra.right_im[..VOCODER_HALF])
        .zip(&mut out[..VOCODER_HALF])
    {
        *power = lr * lr + li * li + rr * rr + ri * ri;
    }
}

fn find_peaks(power: &[f32], peaks: &mut [usize]) -> usize {
    let end = VOCODER_HALF - 1;
    let mut count = 0;
    let mut k = 2;
    let mut prev = power[1];
    let mut curr = power[2];
    while k < end {
        let next = power[k + 1];
        if curr >= next {
            if curr > PEAK_FLOOR && curr > prev {
                peaks[count] = k;
                count += 1;
            }
            // `k + 1` cannot exceed `k`, so jump directly to `k + 2`.
            k += 2;
            if k < end {
                prev = next;
                curr = power[k];
            }
        } else {
            prev = curr;
            curr = next;
            k += 1;
        }
    }
    count
}

fn region_end(i: usize, count: usize, peaks: &[usize], power: &[f32]) -> usize {
    if i + 1 >= count {
        return VOCODER_HALF;
    }
    let mut low = peaks[i] + 1;
    let mut low_power = power[low];
    let next_peak = peaks[i + 1];
    for (j, &v) in power[..next_peak].iter().enumerate().skip(low + 1) {
        if v < low_power {
            low = j;
            low_power = v;
        }
    }
    low + 1
}

/// Phase difference between `older` and `newer` at bin `k`, using the loudest stereo channel/sum.
fn turn(k: usize, current: &Spectra, older: &Spectra, newer: &Spectra) -> f64 {
    let (lr, li, rr, ri) = (
        current.left_re[k],
        current.left_im[k],
        current.right_re[k],
        current.right_im[k],
    );
    let left_lvl = lr * lr + li * li;
    let right_lvl = rr * rr + ri * ri;
    let sum_lvl = (lr + rr) * (lr + rr) + (li + ri) * (li + ri);
    let use_sum = sum_lvl >= left_lvl && sum_lvl >= right_lvl;
    let use_l = if use_sum || left_lvl >= right_lvl {
        1.0
    } else {
        0.0
    };
    let use_r = if use_sum || left_lvl < right_lvl {
        1.0
    } else {
        0.0
    };
    let (ar, ai) = (
        use_l * newer.left_re[k] + use_r * newer.right_re[k],
        use_l * newer.left_im[k] + use_r * newer.right_im[k],
    );
    let (br, bi) = (
        use_l * older.left_re[k] + use_r * older.right_re[k],
        use_l * older.left_im[k] + use_r * older.right_im[k],
    );
    let re = f64::from(ar) * f64::from(br) + f64::from(ai) * f64::from(bi);
    let im = f64::from(ai) * f64::from(br) - f64::from(ar) * f64::from(bi);
    im.atan2(re)
}

/// Wraps phase into `[-pi, pi]`, flushing non-finite values to 0 so one NaN never sticks.
fn principal(x: f64) -> f64 {
    if x.is_finite() {
        x - TAU * (x / TAU).round()
    } else {
        0.0
    }
}

#[allow(clippy::too_many_arguments)]
fn synthesise_channel(
    fft: &RealFft,
    synthesis: &[f32],
    phases_clear: bool,
    cosine: &[f32],
    sine: &[f32],
    real: &[f32],
    imag: &[f32],
    rot_re: &mut [f32],
    rot_im: &mut [f32],
    scratch_re: &mut [f32],
    scratch_im: &mut [f32],
    signal: &mut [f32],
    sum: &mut [f32],
) {
    if phases_clear {
        fft.inverse(real, imag, signal, scratch_re, scratch_im);
    } else {
        rot_re[0] = real[0];
        rot_im[0] = imag[0];
        for (((((&r, &i), &c), &s), out_r), out_i) in real[1..VOCODER_HALF]
            .iter()
            .zip(&imag[1..VOCODER_HALF])
            .zip(&cosine[1..VOCODER_HALF])
            .zip(&sine[1..VOCODER_HALF])
            .zip(&mut rot_re[1..VOCODER_HALF])
            .zip(&mut rot_im[1..VOCODER_HALF])
        {
            *out_r = r * c - i * s;
            *out_i = r * s + i * c;
        }
        fft.inverse(rot_re, rot_im, signal, scratch_re, scratch_im);
    }
    for ((dst, &x), &w) in sum.iter_mut().zip(signal.iter()).zip(synthesis) {
        *dst += x * w;
    }
}

/// Streams a decoder's audio along a `Stretch` curve with zero latency and seamless hand-back.
pub(super) struct Reader {
    curve: Stretch,
    #[cfg(test)]
    origin: i64,
    input: Input,
    vocoder: Vocoder,
    played: isize,
    /// Input frame handed on verbatim once `hand_back` is called.
    raw: Option<isize>,
    end: isize,
    input_ended: bool,
    out_left: Vec<f32>,
    out_right: Vec<f32>,
    output_start: usize,
    available: usize,
}

impl Reader {
    const CAPACITY: usize = 4_096;
    /// Rates where the vocoder settles back to dry within Automix's shortest bar.
    pub(super) const RATES: RangeInclusive<f64> = 16_000.0..=384_000.0;

    /// `None` if `rate` is outside `RATES` (below 16 kHz settle outlasts a bar).
    pub(super) fn new(curve: Stretch, rate: f64) -> Option<Self> {
        if !Self::RATES.contains(&rate) {
            return None;
        }
        let input = Input::new(Vocoder::held(rate) + 8_192);
        let vocoder = Vocoder::new(curve.clone(), rate);
        Some(Self {
            curve,
            #[cfg(test)]
            origin: 0,
            input,
            vocoder,
            played: 0,
            raw: None,
            end: isize::MAX,
            input_ended: false,
            out_left: vec![0.0; Self::CAPACITY],
            out_right: vec![0.0; Self::CAPACITY],
            output_start: 0,
            available: 0,
        })
    }

    #[cfg(test)]
    fn with_origin(curve: Stretch, origin: i64, rate: f64) -> Option<Self> {
        let mut r = Self::new(curve, rate)?;
        r.origin = origin;
        Some(r)
    }

    pub(super) fn dry(&self) -> bool {
        self.vocoder.dry && self.vocoder.dry_from.is_none_or(|at| self.played >= at)
    }

    pub(super) fn is_unity(&self) -> bool {
        self.curve.unity(self.played)
    }

    pub(super) fn input_ended(&self) -> bool {
        self.input_ended
    }

    pub(super) fn available(&self) -> usize {
        self.available
    }

    fn heard(&self) -> isize {
        self.curve.song_at(self.played)
    }

    /// Song frame next to be handed on.
    #[cfg(test)]
    pub(super) fn position(&self) -> i64 {
        self.origin + self.raw.unwrap_or_else(|| self.heard()) as i64
    }

    /// True once handed back and every buffered input frame has been consumed.
    pub(super) fn drained(&self) -> bool {
        self.available == 0 && self.raw.is_some_and(|r| r >= self.input.end)
    }

    /// Switches to verbatim passthrough of buffered input frames (requires speed 1 and dry).
    pub(super) fn hand_back(&mut self) {
        if self.raw.is_some() {
            return;
        }
        debug_assert!(self.curve.unity(self.played), "handed back off speed 1");
        debug_assert!(self.dry(), "handed back while phases are still settling");
        self.raw = Some(self.heard().min(self.input.end));
        self.available = 0;
    }

    #[cfg(test)]
    pub(super) fn channels(&self) -> (&[f32], &[f32]) {
        let range = self.output_start..self.output_start + self.available;
        (&self.out_left[range.clone()], &self.out_right[range])
    }

    /// Copies `count` rendered frames into `dst` (interleaved, `channels` = 1 or 2) and consumes.
    pub(super) fn take_interleaved(
        &mut self,
        dst: &mut Vec<f32>,
        count: usize,
        channels: usize,
    ) -> usize {
        let n = count.min(self.available);
        let start = self.output_start;
        if channels == 1 {
            dst.extend_from_slice(&self.out_left[start..start + n]);
        } else {
            dst.reserve(n * channels);
            for i in start..start + n {
                dst.push(self.out_left[i]);
                dst.push(self.out_right[i]);
            }
        }
        self.consume(n);
        n
    }

    pub(super) fn consume(&mut self, count: usize) {
        let count = count.min(self.available);
        self.output_start += count;
        self.available -= count;
        if let Some(raw) = &mut self.raw {
            *raw += count as isize;
        } else {
            self.played += count as isize;
        }
    }

    #[cfg(test)]
    pub(super) fn append_planar(&mut self, left: &[f32], right: &[f32]) {
        self.input.append_planar(left, right);
    }

    pub(super) fn append_interleaved(&mut self, samples: &[f32], channels: usize) {
        self.input.append_interleaved(samples, channels);
    }

    pub(super) fn end_input(&mut self) {
        if self.input_ended {
            return;
        }
        self.input_ended = true;
        self.end = self.curve.played_frames(self.input.end as f64).ceil() as isize;
    }

    /// Renders up to `CAPACITY` frames once empty; returns available frame count (0 needs input).
    pub(super) fn render(&mut self) -> usize {
        if self.available > 0 {
            return self.available;
        }
        self.output_start = 0;
        if let Some(raw) = self.raw {
            let n = (self.input.end - raw).clamp(0, Self::CAPACITY as isize) as usize;
            self.available = n;
            if n > 0 {
                self.input
                    .read(raw, &mut self.out_left[..n], &mut self.out_right[..n]);
            }
            return self.available;
        }
        let mut count = 0usize;
        while count < Self::CAPACITY
            && self.played + (count as isize) < self.end
            && (self.input_ended || self.vocoder.needs() <= self.input.end)
        {
            if self.vocoder.step(
                &mut self.input,
                &mut self.out_left[count..count + VOCODER_HOP],
                &mut self.out_right[count..count + VOCODER_HOP],
            ) {
                count += VOCODER_HOP;
            }
        }
        self.available = count.min((self.end - self.played).max(0) as usize);
        self.available
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f64 = 48_000.0;

    fn sine(hz: f64, frames: usize, amp: f32) -> Vec<f32> {
        (0..frames)
            .map(|i| amp * (TAU * hz * i as f64 / RATE).sin() as f32)
            .collect()
    }

    fn noise(frames: usize, seed: u32) -> (Vec<f32>, Vec<f32>) {
        let mut a = super::super::automix::tests::white(seed);
        let mut b = super::super::automix::tests::white(seed + 1);
        (
            (0..frames).map(|_| a()).collect(),
            (0..frames).map(|_| b()).collect(),
        )
    }

    fn stretch(
        input: &(Vec<f32>, Vec<f32>),
        curve: Stretch,
        origin: usize,
        rate: f64,
        frames: usize,
        piece: usize,
        take: usize,
    ) -> (Vec<f32>, Vec<f32>) {
        let mut reader = Reader::with_origin(curve, origin as i64, rate).unwrap();
        let mut fed = origin;
        let (mut out_l, mut out_r) = (Vec::new(), Vec::new());
        while out_l.len() < frames {
            let ready = reader.render();
            if ready > 0 {
                let count = ready.min(take).min(frames - out_l.len());
                let (l, r) = reader.channels();
                out_l.extend_from_slice(&l[..count]);
                out_r.extend_from_slice(&r[..count]);
                reader.consume(count);
            } else if reader.input_ended() {
                break;
            } else if fed < input.0.len() {
                let end = (fed + piece).min(input.0.len());
                reader.append_planar(&input.0[fed..end], &input.1[fed..end]);
                fed = end;
            } else {
                reader.end_input();
            }
        }
        (out_l, out_r)
    }

    fn bits(x: &(Vec<f32>, Vec<f32>)) -> Vec<u32> {
        x.0.iter().chain(&x.1).map(|&v| v.to_bits()).collect()
    }

    fn expect_single_and_on_time(out: &[f32], clicks: &[usize], curve: &Stretch) {
        expect_single_and_on_time_within(out, clicks, curve, 2_400);
    }

    fn expect_single_and_on_time_within(
        out: &[f32],
        clicks: &[usize],
        curve: &Stretch,
        radius: usize,
    ) {
        let edges: Vec<f32> = out.windows(2).map(|w| (w[1] - w[0]).abs()).collect();
        for &click in clicks {
            let at = curve.played_frames(click as f64);
            let lo = (at as usize).saturating_sub(radius);
            let hi = (at as usize + radius).min(edges.len());
            let peak = (lo..hi)
                .max_by(|&a, &b| edges[a].total_cmp(&edges[b]))
                .unwrap();
            assert!(
                (peak as f64 - at).abs() <= 48.0,
                "within 1 ms at {click}: peak {peak} vs {at}"
            );
            let echo = (lo..hi)
                .filter(|&i| i.abs_diff(peak) > 48)
                .map(|i| edges[i])
                .fold(0.0f32, f32::max);
            assert!(
                echo < edges[peak] / 4.0,
                "single at {click}: echo {echo} vs peak {}",
                edges[peak]
            );
        }
    }

    #[test]
    fn plays_the_song_as_it_is_from_frame_0_at_speed_1() {
        for rate in [44_100.0, 48_000.0] {
            let input = noise(96_000, 1);
            let out = stretch(
                &input,
                Stretch::new(&[(0.0, 1.0)]).unwrap(),
                10_000,
                rate,
                usize::MAX,
                4_096,
                usize::MAX,
            );
            assert_eq!(
                bits(&out),
                bits(&(input.0[10_000..].to_vec(), input.1[10_000..].to_vec()))
            );
        }
    }

    #[test]
    fn mono_sounds_as_its_left_would_in_stereo() {
        let mut rng = super::super::automix::tests::white(5);
        let mut mono: Vec<f32> = (0..120_000).map(|_| rng()).collect();
        for click in (6_000..120_000).step_by(9_000) {
            mono[click] += 0.8;
        }
        let ramp = [
            (0.0, 1.0),
            (12_000.0, 1.3),
            (30_000.0, 0.7),
            (48_000.0, 1.0),
        ];
        let curve = Stretch::new(&ramp).unwrap();
        let both = (mono.clone(), mono.clone());
        let dual = stretch(&both, curve.clone(), 0, RATE, usize::MAX, 4_096, usize::MAX);

        let mut reader = Reader::new(curve, RATE).unwrap();
        let (mut fed, mut out) = (0, Vec::new());
        loop {
            let ready = reader.render();
            if ready > 0 {
                reader.take_interleaved(&mut out, ready, 1);
            } else if reader.input_ended() {
                break;
            } else if fed < mono.len() {
                let end = (fed + 4_096).min(mono.len());
                reader.append_interleaved(&mono[fed..end], 1);
                fed = end;
            } else {
                reader.end_input();
            }
        }
        let raw = |x: &[f32]| x.iter().map(|v| v.to_bits()).collect::<Vec<_>>();
        assert_eq!(raw(&out), raw(&dual.0));
    }

    #[test]
    fn sounds_the_same_however_it_is_fed_or_taken() {
        for rate in [16_000.0, 44_100.0, 48_000.0, 192_000.0] {
            let mut rng = super::super::automix::tests::white(3);
            let mut left: Vec<f32> = (0..200_000).map(|_| rng()).collect();
            for click in (6_000..200_000).step_by(9_000) {
                left[click] += 0.8;
            }
            let input = (left, sine(220.0, 200_000, 0.5));
            let ramp = [
                (0.0, 1.0),
                (12_000.0, 1.3),
                (30_000.0, 0.7),
                (48_000.0, 1.0),
                (130_000.0, 1.0),
                (142_000.0, 1.3),
                (160_000.0, 0.7),
                (178_000.0, 1.0),
            ];
            let curve = Stretch::new(&ramp).unwrap();
            let whole = stretch(
                &input,
                curve.clone(),
                0,
                rate,
                usize::MAX,
                200_000,
                usize::MAX,
            );
            assert_eq!(whole.0.len(), 201_800);
            for (piece, take) in [(1, usize::MAX), (977, 333), (8_192, 1), (30_000, 4_096)] {
                let got = stretch(&input, curve.clone(), 0, rate, usize::MAX, piece, take);
                assert_eq!(
                    bits(&got),
                    bits(&whole),
                    "{rate} Hz fed {piece} taken {take}"
                );
            }
        }
    }

    #[test]
    fn maps_both_ways_exactly_through_a_ramp() {
        let curve = Stretch::new(&[
            (0.0, 1.0),
            (24_000.0, 1.12),
            (48_000.0, 1.12),
            (72_000.0, 0.94),
        ])
        .unwrap();
        assert!((curve.song_frames(24_000.0) - 24_000.0 * 1.06).abs() < 1e-9);
        assert!((curve.song_frames(48_000.0) - 24_000.0 * 2.18).abs() < 1e-9);
        assert!((curve.song_frames(96_000.0) - 24_000.0 * (2.18 + 1.03 + 0.94)).abs() < 1e-6);

        let (mut last, mut worst) = (f64::NEG_INFINITY, 0.0f64);
        let mut t = -1_000.0;
        while t <= 100_000.0 {
            let s = curve.song_frames(t);
            assert!(s > last);
            last = s;
            worst = worst
                .max((curve.played_frames(s) - t).abs())
                .max((curve.song_frames(curve.played_frames(t)) - t).abs());
            t += 37.5;
        }
        assert!(worst < 1e-6);

        let half = Stretch::new(&[(0.0, 1.0), (1_000.0, 1.002), (1_500.0, 1.0)]).unwrap();
        assert!(
            (1_500..2_000_000isize)
                .step_by(512)
                .all(|f| half.song_at(f + 512) - half.song_at(f) == 512)
        );
    }

    #[test]
    fn refuses_curves_it_cannot_play() {
        assert!(Stretch::new(&[]).is_none());
        assert!(Stretch::new(&[(0.0, 1.31)]).is_none());
        assert!(Stretch::new(&[(0.0, 0.69)]).is_none());
        assert!(Stretch::new(&[(0.0, 1.0), (0.0, 1.1)]).is_none());
        assert!(Stretch::new(&[(-1.0, 1.0)]).is_none());
        assert!(Stretch::new(&[(0.0, 1.0), (f64::INFINITY, 1.1)]).is_none());
        assert!(Stretch::new(&[(0.0, f64::NAN)]).is_none());
        let points: Vec<Point> = (0..=MAX_POINTS).map(|i| (i as f64, 1.0)).collect();
        assert!(Stretch::new(&points[..MAX_POINTS]).is_some());
        assert!(
            Stretch::new(&points).is_none(),
            "more points than fit inline"
        );
        let curve = Stretch::new(&[(0.0, 1.0)]).unwrap();
        for bad_rate in [15_999.0, 384_001.0, f64::NAN] {
            assert!(Reader::new(curve.clone(), bad_rate).is_none());
        }
        let held = Stretch::new(&[(1_000.0, 1.1)]).unwrap();
        assert!((held.song_frames(500.0) - 550.0).abs() < 1e-9);
    }

    #[test]
    fn lasts_as_long_as_its_speed_says() {
        for (speed, frames) in [(0.94, 51_064), (1.06, 45_284), (1.12, 42_858)] {
            let out = stretch(
                &noise(48_000, 4),
                Stretch::new(&[(0.0, speed)]).unwrap(),
                0,
                RATE,
                usize::MAX,
                4_096,
                usize::MAX,
            );
            assert_eq!(out.0.len(), frames);
            let tail: f32 = out.0[out.0.len() - 512..]
                .iter()
                .map(|s| s * s)
                .sum::<f32>()
                / 512.0;
            assert!(tail > 0.005, "tail energy {tail}");
        }
    }

    #[test]
    fn keeps_each_click_single_and_on_time() {
        for (gap, speed, ramp) in [
            (24_000usize, 0.94, 6_000.0),
            (24_000, 1.06, 6_000.0),
            (24_000, 1.12, 6_000.0),
            (5_600, 0.8, 6_000.0),
            (5_600, 1.25, 6_000.0),
            (5_600, 0.8, 120_000.0),
            (5_600, 1.25, 120_000.0),
        ] {
            let mut left = sine(55.0, 144_000, 0.1);
            let clicks: Vec<usize> = (12_000..132_000).step_by(gap).collect();
            for &c in &clicks {
                left[c] += 0.8;
            }
            let curve = Stretch::new(&[(0.0, 1.0), (ramp, speed)]).unwrap();
            let out = stretch(
                &(left.clone(), left),
                curve.clone(),
                0,
                RATE,
                usize::MAX,
                4_096,
                usize::MAX,
            );
            expect_single_and_on_time(&out.0, &clicks, &curve);
        }
    }

    #[test]
    fn handles_close_onset_locks_without_aliasing() {
        // 16th-note drum roll over a harmonic bed forces forward past half-window and backward jumps.
        for speed in [0.8, 1.25] {
            let mut left: Vec<f32> = sine(55.0, 96_000, 0.1)
                .into_iter()
                .zip(sine(440.0, 96_000, 0.15))
                .map(|(a, b)| a + b)
                .collect();
            let clicks: Vec<usize> = (12_000..84_000).step_by(2_800).collect();
            for &c in &clicks {
                left[c] += 0.8;
            }
            let curve = Stretch::new(&[(0.0, 1.0), (6_000.0, speed)]).unwrap();
            let out = stretch(
                &(left.clone(), left),
                curve.clone(),
                0,
                RATE,
                usize::MAX,
                4_096,
                usize::MAX,
            );
            assert!(
                out.0.iter().all(|v| v.is_finite()) && out.1.iter().all(|v| v.is_finite()),
                "speed {speed}: non-finite output"
            );
            let peak = out.0.iter().map(|v| v.abs()).fold(0.0f32, f32::max);
            assert!(peak < 2.0, "speed {speed}: blowup peak {peak}");
            expect_single_and_on_time_within(&out.0, &clicks, &curve, 1_000);
        }
    }

    #[test]
    fn keeps_low_end_attacks_in_phase_across_a_ramp() {
        // 5 ms rectangular pulses concentrate energy below 150 Hz and shouldn't pre-ring mid-ramp.
        let period = 24_000usize;
        let length = 360_000usize;
        let mut left = vec![0.0f32; length];
        let beats: Vec<usize> = (6_000..length - 6_000).step_by(period).collect();
        for &beat in &beats {
            left[beat..beat + 240].fill(0.4);
        }
        let curve = Stretch::new(&[
            (0.0, 1.0),
            (48_000.0, 1.0),
            (240_000.0, 1.05),
            (360_000.0, 1.05),
        ])
        .unwrap();
        let out = stretch(
            &(left.clone(), left),
            curve.clone(),
            0,
            RATE,
            usize::MAX,
            4_096,
            usize::MAX,
        )
        .0;
        for &beat in &beats {
            let at = curve.played_frames(beat as f64).round() as usize;
            if at < 2_400 || at + 2_400 >= out.len() {
                continue;
            }
            let pre_ring = out[at - 120..at - 16]
                .iter()
                .map(|v| v.abs())
                .fold(0.0f32, f32::max);
            let peak = out[at - 16..at + 260]
                .iter()
                .copied()
                .fold(f32::NEG_INFINITY, f32::max);
            assert!(
                peak > 0.25 && pre_ring < peak / 3.0,
                "in phase at {beat} (peak {peak}, pre_ring {pre_ring})"
            );
        }
    }

    #[test]
    fn keeps_a_sines_pitch() {
        let tone = sine(1_000.0, 96_000, 0.5);
        let rises = |x: &[f32]| x.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
        for speed in [0.94, 1.06, 1.12] {
            let out = stretch(
                &(tone.clone(), tone.clone()),
                Stretch::new(&[(0.0, speed)]).unwrap(),
                0,
                RATE,
                usize::MAX,
                4_096,
                usize::MAX,
            )
            .0;
            assert!(rises(&out[24_000..72_000]).abs_diff(rises(&tone[24_000..72_000])) <= 1);
        }
    }

    #[test]
    fn hands_on_the_input_as_it_is_while_at_speed_1() {
        let input = noise(220_000, 6);
        let curve = Stretch::new(&[
            (0.0, 1.0),
            (24_000.0, 1.0),
            (48_000.0, 1.06),
            (72_000.0, 1.0),
            (120_000.0, 1.0),
            (144_000.0, 0.94),
            (168_000.0, 1.0),
        ])
        .unwrap();
        let mut reader = Reader::new(curve.clone(), RATE).unwrap();
        let (mut fed, mut out_l, mut out_r) = (0usize, Vec::new(), Vec::new());
        let (mut source, mut dry, mut asks) = (Vec::new(), Vec::new(), Vec::new());
        loop {
            let before = reader.dry();
            let ready = reader.render();
            if ready > 0 {
                let (l, r) = reader.channels();
                out_l.extend_from_slice(l);
                out_r.extend_from_slice(r);
                let pos = reader.position() as usize;
                source.extend(pos..pos + ready);
                dry.extend(std::iter::repeat_n(before && reader.dry(), ready));
                reader.consume(ready);
            } else if reader.input_ended() {
                break;
            } else if fed < input.0.len() {
                asks.push((out_l.len(), fed as isize - reader.position() as isize));
                let end = (fed + VOCODER_HOP).min(input.0.len());
                reader.append_planar(&input.0[fed..end], &input.1[fed..end]);
                fed = end;
            } else {
                reader.end_input();
            }
        }
        assert_eq!(out_l.len(), 220_000);
        let error: Vec<f32> = (0..out_l.len())
            .map(|i| {
                (out_l[i] - input.0[source[i]])
                    .abs()
                    .max((out_r[i] - input.1[source[i]]).abs())
            })
            .collect();
        assert!(dry.iter().enumerate().all(|(i, &d)| !d || error[i] == 0.0));
        assert!(dry[..22_528].iter().all(|&d| d));
        assert!(dry[90_000..118_784].iter().all(|&d| d));
        assert!(dry[190_000..].iter().all(|&d| d));
        assert!(!dry[22_528..72_000].contains(&true));
        assert!(!dry[118_784..168_000].contains(&true));
        assert!(
            asks.iter()
                .all(|&(p, past)| !dry[p.min(dry.len() - 1)] || past <= VOCODER_HOP as isize)
        );
        assert!(asks.iter().any(|&(_, past)| past > 8_000));

        let mut joins = vec![22_528usize, 118_784];
        for &start in &joins {
            let max_err = error[start..start + VOCODER_HOP]
                .iter()
                .copied()
                .fold(0.0f32, f32::max);
            assert!(max_err < 1e-6, "joins stretched at {start}: {max_err}");
        }
        for back in [72_000usize, 168_000] {
            let idle = back + dry[back..].iter().position(|&d| d).unwrap();
            let flip = error[..idle].iter().rposition(|&e| e != 0.0).unwrap() + 1;
            let max_err = error[flip - 4..flip].iter().copied().fold(0.0f32, f32::max);
            assert!(max_err < 1e-6, "joins dry at {flip}: {max_err}");
            joins.push(flip);
        }

        let mut clicked = sine(55.0, 220_000, 0.1);
        let clicks: Vec<usize> = joins
            .iter()
            .flat_map(|&j| {
                [
                    curve.song_at(j as isize - 1_500) as usize,
                    curve.song_at(j as isize + 1_500) as usize,
                ]
            })
            .collect();
        for &c in &clicks {
            clicked[c] += 0.8;
        }
        let out = stretch(
            &(clicked.clone(), clicked),
            curve.clone(),
            0,
            RATE,
            usize::MAX,
            4_096,
            usize::MAX,
        );
        expect_single_and_on_time(&out.0, &clicks, &curve);
    }

    #[test]
    fn restarts_as_if_it_had_never_idled() {
        let mut chord: Vec<f32> = sine(440.0, 96_000, 0.3)
            .into_iter()
            .zip(sine(1_234.0, 96_000, 0.2))
            .map(|(a, b)| a + b)
            .collect();
        for click in (28_000..96_000).step_by(5_600) {
            chord[click] += 0.8;
        }
        let input = (chord.clone(), sine(330.0, 96_000, 0.5));
        let idling = stretch(
            &input,
            Stretch::new(&[(0.0, 1.0), (24_000.0, 1.0), (48_000.0, 1.06)]).unwrap(),
            0,
            RATE,
            usize::MAX,
            4_096,
            usize::MAX,
        );
        let never = stretch(
            &input,
            Stretch::new(&[(0.0, 1.0 + 4e-9), (24_000.0, 1.0 + 4e-9), (48_000.0, 1.06)]).unwrap(),
            0,
            RATE,
            usize::MAX,
            4_096,
            usize::MAX,
        );
        assert_eq!(idling.0.len(), never.0.len());
        let tail = |x: &(Vec<f32>, Vec<f32>), from: usize| {
            bits(&(x.0[from..].to_vec(), x.1[from..].to_vec()))
        };
        assert_eq!(tail(&idling, 22_528), tail(&never, 22_528));

        let again = stretch(
            &input,
            Stretch::new(&[
                (0.0, 1.0),
                (6_000.0, 1.06),
                (12_000.0, 1.06),
                (18_000.0, 1.0),
                (60_000.0, 1.0),
                (84_000.0, 1.06),
            ])
            .unwrap(),
            0,
            RATE,
            usize::MAX,
            4_096,
            usize::MAX,
        );
        let fresh = stretch(
            &(chord[720..].to_vec(), input.1[720..].to_vec()),
            Stretch::new(&[(0.0, 1.0), (60_000.0, 1.0), (84_000.0, 1.06)]).unwrap(),
            0,
            RATE,
            usize::MAX,
            4_096,
            usize::MAX,
        );
        assert_eq!(tail(&again, 58_880), tail(&fresh, 58_880));
    }

    #[test]
    fn hands_back_the_held_input_as_it_is_and_drains() {
        let input = noise(192_000, 8);
        let origin = 5_000usize;
        let curve = Stretch::new(&[
            (0.0, 1.0),
            (24_000.0, 1.0),
            (48_000.0, 1.06),
            (72_000.0, 1.06),
            (96_000.0, 1.0),
        ])
        .unwrap();
        let mut reader = Reader::with_origin(curve, origin as i64, RATE).unwrap();
        let (mut fed, mut played, mut worst, mut after) = (origin, 0usize, 0.0f32, 0usize);
        let mut exact = true;
        while !reader.drained() {
            if played == 115_000 {
                let pos = reader.position();
                reader.hand_back();
                assert_eq!(reader.position(), pos);
            }
            let ready = reader.render();
            if ready > 0 {
                let cap = if played < 115_000 {
                    115_000 - played
                } else {
                    usize::MAX
                };
                let count = ready.min(777).min(cap);
                let at = reader.position() as usize;
                let (l, r) = reader.channels();
                for i in 0..count {
                    if played + i >= 110_400 {
                        worst = worst
                            .max((l[i] - input.0[at + i]).abs())
                            .max((r[i] - input.1[at + i]).abs());
                    }
                    if played + i >= 115_000 {
                        exact = exact && l[i] == input.0[at + i] && r[i] == input.1[at + i];
                        after += 1;
                    }
                }
                reader.consume(count);
                played += count;
            } else {
                assert!(played < 115_000);
                assert!(fed < input.0.len());
                let end = (fed + 4_096).min(input.0.len());
                reader.append_planar(&input.0[fed..end], &input.1[fed..end]);
                fed = end;
            }
        }
        assert!(worst < 1e-6);
        assert!(exact && after > 0);
        assert_eq!(reader.position(), fed as i64);
    }

    #[test]
    fn hands_back_at_the_end_and_before_rendering() {
        let curve = Stretch::new(&[(0.0, 1.0), (1_000.0, 1.001), (2_000.0, 1.0)]).unwrap();
        let mut reader = Reader::with_origin(curve, 3, RATE).unwrap();
        let n = noise(16_000, 14);
        reader.append_planar(&n.0, &n.1);
        reader.end_input();
        while reader.render() > 0 {
            let avail = reader.available();
            reader.consume(avail);
        }
        reader.hand_back();
        assert!(reader.drained());
        assert_eq!(reader.position(), 16_003);

        // Before rendering, idempotent.
        let input = noise(20_000, 16);
        let curve = Stretch::new(&[(0.0, 1.0), (24_000.0, 1.0), (48_000.0, 1.06)]).unwrap();
        let mut reader = Reader::with_origin(curve, 700, RATE).unwrap();
        reader.append_planar(&input.0, &input.1);
        reader.hand_back();
        reader.hand_back();
        assert_eq!(reader.position(), 700);
        let (mut out_l, mut out_r) = (Vec::new(), Vec::new());
        while reader.render() > 0 {
            let (l, r) = reader.channels();
            out_l.extend_from_slice(l);
            out_r.extend_from_slice(r);
            let avail = reader.available();
            reader.consume(avail);
            let pos = reader.position();
            reader.hand_back();
            assert_eq!(reader.position(), pos);
        }
        assert_eq!(bits(&(out_l, out_r)), bits(&input));
        assert!(reader.drained() && reader.position() == 20_700);
    }

    #[test]
    fn ends_at_once_with_nothing_appended() {
        let curve = Stretch::new(&[(0.0, 1.0), (6_000.0, 1.06)]).unwrap();
        let mut reader = Reader::with_origin(curve, 1_000, RATE).unwrap();
        reader.end_input();
        assert_eq!(reader.render(), 0);
        assert!(reader.input_ended() && reader.position() == 1_000);
    }

    #[test]
    fn shrugs_off_a_sample_that_is_not_finite() {
        let mut input = noise(96_000, 15);
        input.0[48_000] = f32::NAN;
        let curve = Stretch::new(&[(0.0, 1.0), (6_000.0, 1.06)]).unwrap();
        let out = stretch(
            &input,
            curve.clone(),
            0,
            RATE,
            usize::MAX,
            4_096,
            usize::MAX,
        );
        let landing = curve.played_frames(48_000.0) as usize;
        assert!(
            out.0[landing - 512..landing + 512]
                .iter()
                .any(|v| v.is_nan())
        );
        assert!(out.0[landing + 4_096..].iter().all(|v| v.is_finite()));
        assert!(out.1[landing + 4_096..].iter().all(|v| v.is_finite()));
    }

    #[test]
    fn keeps_the_stereo_image() {
        let mut rng = super::super::automix::tests::white(10);
        let mono: Vec<f32> = (0..48_000).map(|_| rng()).collect();
        let curve = Stretch::new(&[(0.0, 1.0), (6_000.0, 1.06)]).unwrap();
        let same = stretch(
            &(mono.clone(), mono.clone()),
            curve.clone(),
            0,
            RATE,
            usize::MAX,
            4_096,
            usize::MAX,
        );
        assert_eq!(same.0.len(), 45_453);
        assert_eq!(same.0, same.1);
        let inverted = stretch(
            &(mono.clone(), mono.iter().map(|&v| -v).collect()),
            curve.clone(),
            0,
            RATE,
            usize::MAX,
            4_096,
            usize::MAX,
        );
        assert_eq!(
            inverted.1,
            inverted.0.iter().map(|&v| -v).collect::<Vec<_>>()
        );
        let panned = stretch(
            &(mono.clone(), vec![0.0; mono.len()]),
            curve,
            0,
            RATE,
            usize::MAX,
            4_096,
            usize::MAX,
        );
        assert!(panned.1.iter().all(|&v| v == 0.0));
    }

    #[test]
    fn starts_mid_song_without_a_click() {
        let tone = sine(440.0, 96_000, 0.5);
        let origin = 30_013usize;
        for speed in [1.0, 0.943, 1.06] {
            let curve = Stretch::new(&[(0.0, speed), (24_000.0, 1.06)]).unwrap();
            let out = stretch(
                &(tone.clone(), tone.clone()),
                curve,
                origin,
                RATE,
                9_600,
                4_096,
                usize::MAX,
            )
            .0;
            let mut joined = Vec::with_capacity(out.len() + 1);
            joined.push(tone[origin - 1]);
            joined.extend_from_slice(&out);
            let max_step = joined
                .windows(2)
                .map(|w| (w[1] - w[0]).abs())
                .fold(0.0f32, f32::max);
            assert!(max_step < 0.035, "speed {speed}: step {max_step}");
            let peak = out[..2_400].iter().map(|v| v.abs()).fold(0.0f32, f32::max);
            assert!(peak > 0.45, "speed {speed}: peak {peak}");
        }
    }

    #[test]
    fn stays_wet_until_buffered_settling_frames_are_consumed() {
        let input = noise(192_000, 19);
        let curve = Stretch::new(&[
            (0.0, 1.0),
            (12_000.0, 1.06),
            (24_000.0, 1.06),
            (36_000.0, 1.0),
        ])
        .unwrap();
        let mut reader = Reader::new(curve, RATE).unwrap();
        reader.append_planar(&input.0, &input.1);
        reader.end_input();

        let mut saw_mid_batch_flip = false;
        while !reader.dry() || reader.played < 36_000 {
            let ready = reader.render();
            assert!(ready > 0);
            if reader.vocoder.dry
                && let Some(dry_from) = reader.vocoder.dry_from
                && reader.played < dry_from
            {
                saw_mid_batch_flip = true;
                assert!(!reader.dry(), "still wet while settling frames stay queued");
                let wet = (dry_from - reader.played) as usize;
                reader.consume(wet - 1);
                assert!(!reader.dry(), "still wet on the last settling frame");
                reader.consume(1);
                assert!(reader.dry(), "dry once settling frames are consumed");
                break;
            }
            reader.consume(ready);
        }
        assert!(saw_mid_batch_flip, "expected dry flip mid-batch");
    }

    #[test]
    fn rejects_curve_whose_song_frames_overflow() {
        assert!(Stretch::new(&[(1e308, 1.2)]).is_none());
        assert!(Stretch::new(&[(0.0, 1.0), (1e308, 1.1)]).is_none());
    }

    #[test]
    fn fast_peak_finder_matches_naive_scan() {
        let mut power = vec![0.0f32; VOCODER_HALF];
        for (i, slot) in power.iter_mut().enumerate() {
            *slot = ((i as f32 * 0.37).sin().abs() + (i as f32 * 1.13).cos().abs()) * 0.5;
        }
        // Include a flat plateau and sub-floor values.
        power[10] = 0.9;
        power[11] = 0.9;
        power[20] = PEAK_FLOOR * 0.5;
        let mut fast = vec![0usize; VOCODER_HALF];
        let count = find_peaks(&power, &mut fast);
        let naive: Vec<usize> = (2..VOCODER_HALF - 1)
            .filter(|&k| {
                power[k] > PEAK_FLOOR && power[k] > power[k - 1] && power[k] >= power[k + 1]
            })
            .collect();
        assert_eq!(&fast[..count], naive.as_slice());
    }
}
