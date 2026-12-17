//! Ten peaking filters, run in the device callback so a change is heard at
//! once rather than after the audio already decoded ahead.

#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::*;
use std::f64::consts::{PI, SQRT_2};

use crate::i18n::tr_noop;

/// Each band's centre in Hz, an octave apart.
pub const BANDS: [f64; 10] = [
    31.0, 62.0, 125.0, 250.0, 500.0, 1_000.0, 2_000.0, 4_000.0, 8_000.0, 16_000.0,
];
/// The furthest a band goes either way, in dB.
pub const MAX_DB: f32 = 12.0;
/// The decoder only gives mono or stereo; channels past this would pass
/// through unfiltered.
const MAX_CHANNELS: usize = 2;
/// How wide the peaks are: an octave.
const Q: f64 = SQRT_2;
/// How fast a gain glides to a new setting, in dB a second: the whole
/// 12 dB in 75 ms, so a slider's steps never click.
const GLIDE: f32 = 160.0;
/// Frames between new coefficients while gliding.
const BLOCK: usize = 32;
/// Filter memory below this is flushed to zero, as denormal floats would
/// slow every sample down once the music goes quiet.
const DENORMAL: f32 = 1e-20;
/// Sixth-octave points from 20 Hz to 20 kHz where combined headroom is sampled.
const GRID_LEN: usize = 64;

pub type Gains = [f32; BANDS.len()];

/// Starting points: each band's gain in dB, from low to high. Named in
/// English, shown through `i18n::text`.
pub const PRESETS: [(&str, Gains); 7] = [
    (tr_noop!("Flat"), [0.0; 10]),
    (
        tr_noop!("Bass boost"),
        [6.0, 6.0, 4.0, 2.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    ),
    (
        tr_noop!("Treble boost"),
        [0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 2.0, 4.0, 5.0, 6.0],
    ),
    (
        tr_noop!("Vocal"),
        [-2.0, -2.0, -1.0, 1.0, 3.0, 4.0, 3.0, 2.0, 1.0, 0.0],
    ),
    (
        tr_noop!("Rock"),
        [4.0, 4.0, 2.0, 0.0, -2.0, -1.0, 1.0, 3.0, 4.0, 4.0],
    ),
    (
        tr_noop!("Electronic"),
        [5.0, 5.0, 3.0, 1.0, 0.0, -1.0, 1.0, 3.0, 4.0, 4.0],
    ),
    (
        tr_noop!("Acoustic"),
        [3.0, 3.0, 2.0, 1.0, 1.0, 1.0, 2.0, 2.0, 2.0, 2.0],
    ),
];

/// The preset at `index` as shown: a built-in one in the language shown,
/// the user's own, `name`, as typed.
pub fn preset_label(index: usize, name: &str) -> &str {
    PRESETS
        .get(index)
        .map_or(name, |&(id, _)| crate::i18n::text(id))
}

/// Coefficients of one band's peaking filter, normalised by a0 (RBJ's
/// Audio EQ Cookbook). A peaking filter's b1 equals its a1, so only a1 is kept.
#[derive(Debug, Default, Clone, Copy)]
struct Biquad {
    b0: f32,
    b2: f32,
    a1: f32,
    a2: f32,
}

impl Biquad {
    fn from_trig((neg_two_cos, alpha): (f64, f64), db: f32) -> Self {
        // A centre at or past Nyquist makes the filter unstable, which would
        // turn the music into full-scale noise; such a band passes through.
        if alpha == 0.0 {
            return Self {
                b0: 1.0,
                ..Self::default()
            };
        }
        let a = 10f64.powf(f64::from(db) / 40.0);
        let [b0, b2, a0, a1, a2] = [
            1.0 + alpha * a,
            1.0 - alpha * a,
            1.0 + alpha / a,
            neg_two_cos,
            1.0 - alpha / a,
        ];
        Self {
            b0: (b0 / a0) as f32,
            b2: (b2 / a0) as f32,
            a1: (a1 / a0) as f32,
            a2: (a2 / a0) as f32,
        }
    }

    #[cfg(test)]
    fn new(band: usize, db: f32, rate: u32) -> Self {
        Self::from_trig(make_band_trig(rate)[band], db)
    }
}

#[derive(Debug)]
pub(super) struct Equaliser {
    /// The gains set, flat while off.
    target: Gains,
    /// The gains the filters are at, gliding toward `target`.
    playing: Gains,
    /// The format the filters were made for.
    rate: u32,
    channels: usize,
    /// Cached `(-2 * cos(w0), alpha)` per band for `rate` (`(0, 0)` past Nyquist).
    band_trig: [(f64, f64); BANDS.len()],
    /// Cached `(sin(w), cos(w), sin(2w), cos(2w))` on the headroom frequency grid.
    grid_trig: [(f64, f64, f64, f64); GRID_LEN],
    /// Every band's filter, so the memory keeps its layout as gains change.
    filters: [Biquad; BANDS.len()],
    /// Kept through a change of gains, as zeroing it mid-song would click;
    /// sized for the most channels, so the device callback never allocates.
    memory: [[f32; 2]; BANDS.len() * MAX_CHANNELS],
    /// Lowers the whole signal by the peak of the combined boost, so the
    /// bands cannot push the music past full scale.
    preamp: f32,
    /// Frames the filters still run once glided to flat, so what rings in
    /// their memory dies away rather than being cut off with a click.
    ringing: usize,
    /// Remaining ring-out frames per band after returning to 0 dB; a flat
    /// band at 0 is skipped completely.
    band_ringing: [usize; BANDS.len()],
    // True once flat and ring-out finished, skipping per-callback checks and clears.
    resting: bool,
}

impl Default for Equaliser {
    fn default() -> Self {
        Self {
            target: [0.0; BANDS.len()],
            playing: [0.0; BANDS.len()],
            rate: 0,
            channels: 0,
            band_trig: [(0.0, 0.0); BANDS.len()],
            grid_trig: [(0.0, 0.0, 0.0, 0.0); GRID_LEN],
            filters: [Biquad::default(); BANDS.len()],
            memory: [[0.0; 2]; BANDS.len() * MAX_CHANNELS],
            preamp: 0.0,
            ringing: 0,
            band_ringing: [0; BANDS.len()],
            resting: true,
        }
    }
}

impl Equaliser {
    /// `None` turns the equaliser off.
    pub(super) fn set(&mut self, gains: Option<Gains>) {
        self.target = gains.map_or([0.0; BANDS.len()], |g| {
            g.map(|db| db.clamp(-MAX_DB, MAX_DB))
        });
        self.resting = false;
    }

    /// Glided to flat, or never moved from it.
    fn flat(&self) -> bool {
        self.playing == [0.0; BANDS.len()] && self.target == self.playing
    }

    pub(super) fn process(&mut self, samples: &mut [f32], rate: u32, channels: usize) {
        if self.resting || samples.is_empty() {
            return;
        }
        // Clear idle filter state once; resuming with stale music in memory would thump.
        if self.ringing == 0 && self.flat() || rate == 0 || channels == 0 {
            self.memory.fill([0.0; 2]);
            self.band_ringing = [0; BANDS.len()];
            self.resting = rate != 0 && channels != 0;
            return;
        }
        if rate != self.rate || channels != self.channels {
            if rate != self.rate {
                self.band_trig = make_band_trig(rate);
                self.grid_trig = make_grid_trig(rate);
            }
            if channels != self.channels {
                self.memory.fill([0.0; 2]);
                self.band_ringing = [0; BANDS.len()];
            }
            self.filters = filters_from_trig(self.playing, &self.band_trig);
            self.preamp = headroom_cached(&self.filters, &self.grid_trig);
            (self.rate, self.channels) = (rate, channels);
        }
        let frames = samples.len() / channels;
        let samples = &mut samples[..frames * channels];
        let start = self.playing;
        let per_frame = GLIDE / rate as f32;
        // Frames until every band arrives, in whole blocks.
        let gliding = if start == self.target {
            0
        } else {
            let furthest = (start.iter().zip(&self.target))
                .map(|(a, b)| (a - b).abs())
                .fold(0.0, f32::max);
            ((furthest / per_frame).ceil() as usize)
                .next_multiple_of(BLOCK)
                .min(frames)
        };
        let (mut ratio, mut end_preamp) = (1.0, self.preamp);
        if gliding > 0 {
            let end = toward(start, self.target, per_frame * gliding as f32);
            let end_filters = filters_from_trig(end, &self.band_trig);
            end_preamp = headroom_cached(&end_filters, &self.grid_trig);
            // A steady ratio moves the preamp evenly in dB, as the gains move.
            ratio = (end_preamp / self.preamp).powf(1.0 / gliding as f32);
        }
        let mut active = [0usize; BANDS.len()];
        let mut n_active = 0;
        for (band, ((&from, &to), &ring)) in start
            .iter()
            .zip(&self.target)
            .zip(&self.band_ringing)
            .enumerate()
        {
            if from != 0.0 || to != 0.0 || ring > 0 {
                active[n_active] = band;
                n_active += 1;
            }
        }
        let active = &active[..n_active];
        let (glide_part, steady_part) = samples.split_at_mut(gliding * channels);
        let (memories, _) = self.memory.as_chunks_mut::<{ BANDS.len() }>();
        if !glide_part.is_empty() {
            let mut done = 0;
            for block in glide_part.chunks_mut(BLOCK * channels) {
                done += block.len() / channels;
                let gains = toward(start, self.target, per_frame * done as f32);
                for (band, (&db, was)) in gains.iter().zip(&self.playing).enumerate() {
                    if db != *was {
                        self.filters[band] = Biquad::from_trig(self.band_trig[band], db);
                    }
                }
                self.playing = gains;
                for frame in block.chunks_exact_mut(channels) {
                    self.preamp *= ratio;
                    for (sample, memory) in frame.iter_mut().zip(memories.iter_mut()) {
                        let mut x = *sample;
                        // Transposed direct form II, with b1 = a1.
                        for &band in active {
                            let f = self.filters[band];
                            let [z1, z2] = &mut memory[band];
                            let y = f.b0 * x + *z1;
                            *z1 = f.a1 * (x - y) + *z2;
                            *z2 = f.b2 * x - f.a2 * y;
                            x = y;
                        }
                        *sample = x * self.preamp;
                    }
                }
            }
        }
        // Exactly, past the ramp's rounding.
        self.preamp = end_preamp;
        if !steady_part.is_empty() {
            match channels {
                2 => {
                    let (mem_l, mem_r) = {
                        let (l, r) = memories.split_at_mut(1);
                        (&mut l[0], &mut r[0])
                    };
                    process_steady_stereo(
                        steady_part,
                        &self.filters,
                        mem_l,
                        mem_r,
                        active,
                        self.preamp,
                    );
                }
                1 => {
                    process_steady_mono(
                        steady_part,
                        &self.filters,
                        &mut memories[0],
                        active,
                        self.preamp,
                    );
                }
                _ => {
                    for frame in steady_part.chunks_exact_mut(channels) {
                        for (sample, memory) in frame.iter_mut().zip(memories.iter_mut()) {
                            let mut x = *sample;
                            for &band in active {
                                let f = self.filters[band];
                                let [z1, z2] = &mut memory[band];
                                let y = f.b0 * x + *z1;
                                *z1 = f.a1 * (x - y) + *z2;
                                *z2 = f.b2 * x - f.a2 * y;
                                x = y;
                            }
                            *sample = x * self.preamp;
                        }
                    }
                }
            }
        }
        let ring_frames = rate as usize / 10;
        let steady_frames = frames - gliding;
        // A tenth of a second takes even a full-scale bass note's ringing
        // down to about -60 dB.
        self.ringing = if self.flat() {
            self.ringing.saturating_sub(steady_frames)
        } else {
            ring_frames
        };
        for (band, ((&play, &to), ring)) in self
            .playing
            .iter()
            .zip(&self.target)
            .zip(&mut self.band_ringing)
            .enumerate()
        {
            if play == 0.0 && to == 0.0 {
                *ring = ring.saturating_sub(steady_frames);
                if *ring == 0 {
                    for ch in 0..MAX_CHANNELS {
                        self.memory[ch * BANDS.len() + band] = [0.0; 2];
                    }
                }
            } else {
                *ring = ring_frames;
            }
        }
        // A filter that blew up anyway is put back at rest rather than left
        // sending infinities to the device.
        for z in self.memory.iter_mut().flatten() {
            if z.abs() < DENORMAL || !z.is_finite() {
                *z = 0.0;
            }
        }
    }
}

fn process_steady_stereo(
    samples: &mut [f32],
    filters: &[Biquad; BANDS.len()],
    mem_l: &mut [[f32; 2]; BANDS.len()],
    mem_r: &mut [[f32; 2]; BANDS.len()],
    active: &[usize],
    preamp: f32,
) {
    if active.is_empty() {
        if preamp != 1.0 {
            for s in samples.iter_mut() {
                *s *= preamp;
            }
        }
        return;
    }
    let frames = samples.as_chunks_mut::<2>().0;
    #[cfg(target_arch = "x86_64")]
    {
        if active.len() >= 4 && frames.len() >= active.len() && crate::audio::has_avx2_fma() {
            // SAFETY: `has_avx2_fma()` proves AVX2 at runtime, `active.len() == N256 * 4 + REM`,
            // and `frames.len() >= active.len()`.
            unsafe {
                match active.len() {
                    4 => run_steady_stereo_avx2::<1, 0>(
                        frames, filters, mem_l, mem_r, active, preamp,
                    ),
                    5 => run_steady_stereo_avx2::<1, 1>(
                        frames, filters, mem_l, mem_r, active, preamp,
                    ),
                    6 => run_steady_stereo_avx2::<1, 2>(
                        frames, filters, mem_l, mem_r, active, preamp,
                    ),
                    7 => run_steady_stereo_avx2::<1, 3>(
                        frames, filters, mem_l, mem_r, active, preamp,
                    ),
                    8 => run_steady_stereo_avx2::<2, 0>(
                        frames, filters, mem_l, mem_r, active, preamp,
                    ),
                    9 => run_steady_stereo_avx2::<2, 1>(
                        frames, filters, mem_l, mem_r, active, preamp,
                    ),
                    10 => run_steady_stereo_avx2::<2, 2>(
                        frames, filters, mem_l, mem_r, active, preamp,
                    ),
                    _ => unreachable!(),
                }
            }
            return;
        }
        process_steady_stereo_sse2(frames, filters, mem_l, mem_r, active, preamp);
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let last = active.len() - 1;
        for (idx, &band) in active.iter().enumerate() {
            let f = filters[band];
            let (b0, b2, a1, a2) = (f.b0, f.b2, f.a1, f.a2);
            let [mut z1_l, mut z2_l] = mem_l[band];
            let [mut z1_r, mut z2_r] = mem_r[band];
            if idx == last && preamp != 1.0 {
                for frame in frames.iter_mut() {
                    let xl = frame[0];
                    let yl = b0 * xl + z1_l;
                    z1_l = a1 * (xl - yl) + z2_l;
                    z2_l = b2 * xl - a2 * yl;
                    frame[0] = yl * preamp;

                    let xr = frame[1];
                    let yr = b0 * xr + z1_r;
                    z1_r = a1 * (xr - yr) + z2_r;
                    z2_r = b2 * xr - a2 * yr;
                    frame[1] = yr * preamp;
                }
            } else {
                for frame in frames.iter_mut() {
                    let xl = frame[0];
                    let yl = b0 * xl + z1_l;
                    z1_l = a1 * (xl - yl) + z2_l;
                    z2_l = b2 * xl - a2 * yl;
                    frame[0] = yl;

                    let xr = frame[1];
                    let yr = b0 * xr + z1_r;
                    z1_r = a1 * (xr - yr) + z2_r;
                    z2_r = b2 * xr - a2 * yr;
                    frame[1] = yr;
                }
            }
            mem_l[band] = [z1_l, z2_l];
            mem_r[band] = [z1_r, z2_r];
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn load_stereo_sse2(frame: &[f32; 2]) -> __m128 {
    // SAFETY: `frame` holds 2 contiguous `f32`s (8 bytes); unaligned `f64` read is in bounds
    // and SSE2 is baseline on x86_64.
    unsafe { _mm_castpd_ps(_mm_set_sd(frame.as_ptr().cast::<f64>().read_unaligned())) }
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn store_stereo_sse2(frame: &mut [f32; 2], v: __m128) {
    // SAFETY: `frame` holds 2 contiguous `f32`s (8 bytes); unaligned `f64` write is in bounds
    // and SSE2 is baseline on x86_64.
    unsafe {
        frame
            .as_mut_ptr()
            .cast::<f64>()
            .write_unaligned(_mm_cvtsd_f64(_mm_castps_pd(v)));
    }
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn set_stereo_sse2(l: f32, r: f32) -> __m128 {
    // SAFETY: SSE2 is baseline on x86_64.
    unsafe { _mm_set_ps(0.0, 0.0, r, l) }
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn unpack_stereo_sse2(v: __m128) -> (f32, f32) {
    // SAFETY: SSE2 is baseline on x86_64.
    unsafe {
        (
            _mm_cvtss_f32(v),
            _mm_cvtss_f32(_mm_shuffle_ps::<0x55>(v, v)),
        )
    }
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn biquad_step_sse2(f: &Biquad, z1: &mut __m128, z2: &mut __m128, x: __m128) -> __m128 {
    // SAFETY: SSE2 is baseline on x86_64.
    unsafe {
        let b0 = _mm_set1_ps(f.b0);
        let b2 = _mm_set1_ps(f.b2);
        let a1 = _mm_set1_ps(f.a1);
        let a2 = _mm_set1_ps(f.a2);
        let y = _mm_add_ps(_mm_mul_ps(b0, x), *z1);
        *z1 = _mm_add_ps(_mm_mul_ps(a1, _mm_sub_ps(x, y)), *z2);
        *z2 = _mm_sub_ps(_mm_mul_ps(b2, x), _mm_mul_ps(a2, y));
        y
    }
}

/// Single-pass SSE2 2-lane stereo cascade: processes L and R in parallel in 1 register and
/// touches `frames` only once, using bit-exact IEEE-754 mul/add/sub matching scalar mono.
#[cfg(target_arch = "x86_64")]
fn process_steady_stereo_sse2(
    frames: &mut [[f32; 2]],
    filters: &[Biquad; BANDS.len()],
    mem_l: &mut [[f32; 2]; BANDS.len()],
    mem_r: &mut [[f32; 2]; BANDS.len()],
    active: &[usize],
    preamp: f32,
) {
    let n = active.len();
    // SAFETY: SSE2 is baseline on x86_64 and `n <= BANDS.len()`.
    unsafe {
        let zero = _mm_setzero_ps();
        let mut b0 = [zero; BANDS.len()];
        let mut b2 = [zero; BANDS.len()];
        let mut a1 = [zero; BANDS.len()];
        let mut a2 = [zero; BANDS.len()];
        let mut z1 = [zero; BANDS.len()];
        let mut z2 = [zero; BANDS.len()];
        for (k, &band) in active.iter().enumerate() {
            let f = filters[band];
            b0[k] = _mm_set1_ps(f.b0);
            b2[k] = _mm_set1_ps(f.b2);
            a1[k] = _mm_set1_ps(f.a1);
            a2[k] = _mm_set1_ps(f.a2);
            z1[k] = set_stereo_sse2(mem_l[band][0], mem_r[band][0]);
            z2[k] = set_stereo_sse2(mem_l[band][1], mem_r[band][1]);
        }
        let apply_preamp = preamp != 1.0;
        let v_preamp = _mm_set1_ps(preamp);
        for frame in frames.iter_mut() {
            let mut x = load_stereo_sse2(frame);
            for k in 0..n {
                let y = _mm_add_ps(_mm_mul_ps(b0[k], x), z1[k]);
                z1[k] = _mm_add_ps(_mm_mul_ps(a1[k], _mm_sub_ps(x, y)), z2[k]);
                z2[k] = _mm_sub_ps(_mm_mul_ps(b2[k], x), _mm_mul_ps(a2[k], y));
                x = y;
            }
            if apply_preamp {
                x = _mm_mul_ps(x, v_preamp);
            }
            store_stereo_sse2(frame, x);
        }
        for (k, &band) in active.iter().enumerate() {
            let (z1_l, z1_r) = unpack_stereo_sse2(z1[k]);
            let (z2_l, z2_r) = unpack_stereo_sse2(z2[k]);
            mem_l[band] = [z1_l, z2_l];
            mem_r[band] = [z1_r, z2_r];
        }
    }
}

/// Single-pass pipelined AVX2+SSE2 stereo cascade: runs 4 cascaded stereo bands per `__m256`
/// (pipelined by 1 frame per band) with zero FMA contraction so output is bit-for-bit identical
/// to scalar mono while overlapping all active bands in a single pass over `frames`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn run_steady_stereo_avx2<const N256: usize, const REM: usize>(
    frames: &mut [[f32; 2]],
    filters: &[Biquad; BANDS.len()],
    mem_l: &mut [[f32; 2]; BANDS.len()],
    mem_r: &mut [[f32; 2]; BANDS.len()],
    active: &[usize],
    preamp: f32,
) {
    let m = N256 * 4 + REM;
    debug_assert!(m <= BANDS.len() && active.len() == m && frames.len() >= m);

    {
        let zero = _mm_setzero_ps();
        let mut bf = [Biquad::default(); BANDS.len()];
        let mut z1 = [zero; BANDS.len()];
        let mut z2 = [zero; BANDS.len()];
        let mut carry = [zero; BANDS.len()];
        for (k, &band) in active.iter().enumerate() {
            bf[k] = filters[band];
            z1[k] = set_stereo_sse2(mem_l[band][0], mem_r[band][0]);
            z2[k] = set_stereo_sse2(mem_l[band][1], mem_r[band][1]);
        }

        // Prologue: fill the `m`-stage pipeline so band `k` holds state after frame `m - 2 - k`.
        for (p, frame) in frames.iter().enumerate().take(m - 1) {
            for k in (1..=p).rev() {
                carry[k + 1] = biquad_step_sse2(&bf[k], &mut z1[k], &mut z2[k], carry[k]);
            }
            carry[1] = biquad_step_sse2(&bf[0], &mut z1[0], &mut z2[0], load_stereo_sse2(frame));
        }

        macro_rules! pack4_v {
            ($a:expr, $b:expr, $c:expr, $d:expr) => {{
                let lo = _mm_movelh_ps($a, $b);
                let hi = _mm_movelh_ps($c, $d);
                _mm256_insertf128_ps::<1>(_mm256_castps128_ps256(lo), hi)
            }};
        }
        macro_rules! pack4_c {
            ($c0:expr, $c1:expr, $c2:expr, $c3:expr) => {
                _mm256_set_ps($c3, $c3, $c2, $c2, $c1, $c1, $c0, $c0)
            };
        }
        macro_rules! shift_in_4 {
            ($in_lr:expr, $y:expr) => {{
                let y_lo = _mm256_castps256_ps128($y);
                let y_hi = _mm256_extractf128_ps::<1>($y);
                let new_lo = _mm_movelh_ps($in_lr, y_lo);
                let new_hi = _mm_shuffle_ps::<0x4E>(y_lo, y_hi);
                (
                    _mm256_insertf128_ps::<1>(_mm256_castps128_ps256(new_lo), new_hi),
                    _mm_movehl_ps(y_hi, y_hi),
                )
            }};
        }

        let b0_0 = pack4_c!(bf[0].b0, bf[1].b0, bf[2].b0, bf[3].b0);
        let b2_0 = pack4_c!(bf[0].b2, bf[1].b2, bf[2].b2, bf[3].b2);
        let a1_0 = pack4_c!(bf[0].a1, bf[1].a1, bf[2].a1, bf[3].a1);
        let a2_0 = pack4_c!(bf[0].a2, bf[1].a2, bf[2].a2, bf[3].a2);
        let mut z1_0 = pack4_v!(z1[0], z1[1], z1[2], z1[3]);
        let mut z2_0 = pack4_v!(z2[0], z2[1], z2[2], z2[3]);
        let mut y0 = pack4_v!(
            carry[1],
            carry[2],
            carry[3],
            if m > 4 { carry[4] } else { zero }
        );

        let (b0_1, b2_1, a1_1, a2_1, mut z1_1, mut z2_1, mut y1) = if N256 == 2 {
            (
                pack4_c!(bf[4].b0, bf[5].b0, bf[6].b0, bf[7].b0),
                pack4_c!(bf[4].b2, bf[5].b2, bf[6].b2, bf[7].b2),
                pack4_c!(bf[4].a1, bf[5].a1, bf[6].a1, bf[7].a1),
                pack4_c!(bf[4].a2, bf[5].a2, bf[6].a2, bf[7].a2),
                pack4_v!(z1[4], z1[5], z1[6], z1[7]),
                pack4_v!(z2[4], z2[5], z2[6], z2[7]),
                pack4_v!(
                    carry[5],
                    carry[6],
                    carry[7],
                    if REM > 0 { carry[8] } else { zero }
                ),
            )
        } else {
            let z = _mm256_setzero_ps();
            (z, z, z, z, z, z, z)
        };

        let base = N256 * 4;
        let (b0_p, b2_p, a1_p, a2_p, mut z1_p, mut z2_p, mut yp) = if REM >= 2 {
            let (f0, f1) = (bf[base], bf[base + 1]);
            (
                _mm_set_ps(f1.b0, f1.b0, f0.b0, f0.b0),
                _mm_set_ps(f1.b2, f1.b2, f0.b2, f0.b2),
                _mm_set_ps(f1.a1, f1.a1, f0.a1, f0.a1),
                _mm_set_ps(f1.a2, f1.a2, f0.a2, f0.a2),
                _mm_movelh_ps(z1[base], z1[base + 1]),
                _mm_movelh_ps(z2[base], z2[base + 1]),
                _mm_movelh_ps(
                    carry[base + 1],
                    if REM == 3 { carry[base + 2] } else { zero },
                ),
            )
        } else {
            (zero, zero, zero, zero, zero, zero, zero)
        };

        let (b0_s, b2_s, a1_s, a2_s, mut z1_s, mut z2_s) = if REM == 1 || REM == 3 {
            let fs = bf[m - 1];
            (
                _mm_set1_ps(fs.b0),
                _mm_set1_ps(fs.b2),
                _mm_set1_ps(fs.a1),
                _mm_set1_ps(fs.a2),
                z1[m - 1],
                z2[m - 1],
            )
        } else {
            (zero, zero, zero, zero, zero, zero)
        };

        let apply_preamp = preamp != 1.0;
        let v_preamp = _mm_set1_ps(preamp);
        let n_frames = frames.len();
        let delay = m - 1;

        for t in delay..n_frames {
            let in_lr = load_stereo_sse2(&frames[t]);
            let (x0, feed0) = shift_in_4!(in_lr, y0);

            let out_lr = if N256 == 2 {
                let (x1, feed1) = shift_in_4!(feed0, y1);

                let ny0 = _mm256_add_ps(_mm256_mul_ps(b0_0, x0), z1_0);
                z1_0 = _mm256_add_ps(_mm256_mul_ps(a1_0, _mm256_sub_ps(x0, ny0)), z2_0);
                z2_0 = _mm256_sub_ps(_mm256_mul_ps(b2_0, x0), _mm256_mul_ps(a2_0, ny0));
                y0 = ny0;

                let ny1 = _mm256_add_ps(_mm256_mul_ps(b0_1, x1), z1_1);
                z1_1 = _mm256_add_ps(_mm256_mul_ps(a1_1, _mm256_sub_ps(x1, ny1)), z2_1);
                z2_1 = _mm256_sub_ps(_mm256_mul_ps(b2_1, x1), _mm256_mul_ps(a2_1, ny1));
                y1 = ny1;

                match REM {
                    0 => {
                        let y1_hi = _mm256_extractf128_ps::<1>(y1);
                        _mm_movehl_ps(y1_hi, y1_hi)
                    }
                    1 => {
                        let ys = _mm_add_ps(_mm_mul_ps(b0_s, feed1), z1_s);
                        z1_s = _mm_add_ps(_mm_mul_ps(a1_s, _mm_sub_ps(feed1, ys)), z2_s);
                        z2_s = _mm_sub_ps(_mm_mul_ps(b2_s, feed1), _mm_mul_ps(a2_s, ys));
                        ys
                    }
                    2 => {
                        let xp = _mm_movelh_ps(feed1, yp);
                        let nyp = _mm_add_ps(_mm_mul_ps(b0_p, xp), z1_p);
                        z1_p = _mm_add_ps(_mm_mul_ps(a1_p, _mm_sub_ps(xp, nyp)), z2_p);
                        z2_p = _mm_sub_ps(_mm_mul_ps(b2_p, xp), _mm_mul_ps(a2_p, nyp));
                        yp = nyp;
                        _mm_movehl_ps(yp, yp)
                    }
                    _ => unreachable!(),
                }
            } else {
                let ny0 = _mm256_add_ps(_mm256_mul_ps(b0_0, x0), z1_0);
                z1_0 = _mm256_add_ps(_mm256_mul_ps(a1_0, _mm256_sub_ps(x0, ny0)), z2_0);
                z2_0 = _mm256_sub_ps(_mm256_mul_ps(b2_0, x0), _mm256_mul_ps(a2_0, ny0));
                y0 = ny0;

                match REM {
                    0 => {
                        let y0_hi = _mm256_extractf128_ps::<1>(y0);
                        _mm_movehl_ps(y0_hi, y0_hi)
                    }
                    1 => {
                        let ys = _mm_add_ps(_mm_mul_ps(b0_s, feed0), z1_s);
                        z1_s = _mm_add_ps(_mm_mul_ps(a1_s, _mm_sub_ps(feed0, ys)), z2_s);
                        z2_s = _mm_sub_ps(_mm_mul_ps(b2_s, feed0), _mm_mul_ps(a2_s, ys));
                        ys
                    }
                    2 => {
                        let xp = _mm_movelh_ps(feed0, yp);
                        let nyp = _mm_add_ps(_mm_mul_ps(b0_p, xp), z1_p);
                        z1_p = _mm_add_ps(_mm_mul_ps(a1_p, _mm_sub_ps(xp, nyp)), z2_p);
                        z2_p = _mm_sub_ps(_mm_mul_ps(b2_p, xp), _mm_mul_ps(a2_p, nyp));
                        yp = nyp;
                        _mm_movehl_ps(yp, yp)
                    }
                    3 => {
                        let xp = _mm_movelh_ps(feed0, yp);
                        let xs = _mm_movehl_ps(yp, yp);

                        let nyp = _mm_add_ps(_mm_mul_ps(b0_p, xp), z1_p);
                        z1_p = _mm_add_ps(_mm_mul_ps(a1_p, _mm_sub_ps(xp, nyp)), z2_p);
                        z2_p = _mm_sub_ps(_mm_mul_ps(b2_p, xp), _mm_mul_ps(a2_p, nyp));
                        yp = nyp;

                        let ys = _mm_add_ps(_mm_mul_ps(b0_s, xs), z1_s);
                        z1_s = _mm_add_ps(_mm_mul_ps(a1_s, _mm_sub_ps(xs, ys)), z2_s);
                        z2_s = _mm_sub_ps(_mm_mul_ps(b2_s, xs), _mm_mul_ps(a2_s, ys));
                        ys
                    }
                    _ => unreachable!(),
                }
            };

            let out_lr = if apply_preamp {
                _mm_mul_ps(out_lr, v_preamp)
            } else {
                out_lr
            };
            store_stereo_sse2(&mut frames[t - delay], out_lr);
        }

        // Unpack SIMD registers back into per-band states and carries for the epilogue drain.
        macro_rules! unpack4 {
            ($v:expr, $dst:expr, $off:expr) => {{
                let lo = _mm256_castps256_ps128($v);
                let hi = _mm256_extractf128_ps::<1>($v);
                $dst[$off] = lo;
                $dst[$off + 1] = _mm_movehl_ps(lo, lo);
                $dst[$off + 2] = hi;
                $dst[$off + 3] = _mm_movehl_ps(hi, hi);
            }};
        }

        unpack4!(z1_0, z1, 0);
        unpack4!(z2_0, z2, 0);
        {
            let lo = _mm256_castps256_ps128(y0);
            let hi = _mm256_extractf128_ps::<1>(y0);
            carry[1] = lo;
            carry[2] = _mm_movehl_ps(lo, lo);
            carry[3] = hi;
            if m > 4 {
                carry[4] = _mm_movehl_ps(hi, hi);
            }
        }

        if N256 == 2 {
            unpack4!(z1_1, z1, 4);
            unpack4!(z2_1, z2, 4);
            let lo = _mm256_castps256_ps128(y1);
            let hi = _mm256_extractf128_ps::<1>(y1);
            carry[5] = lo;
            carry[6] = _mm_movehl_ps(lo, lo);
            carry[7] = hi;
            if REM > 0 {
                carry[8] = _mm_movehl_ps(hi, hi);
            }
        }

        if REM >= 2 {
            z1[base] = z1_p;
            z1[base + 1] = _mm_movehl_ps(z1_p, z1_p);
            z2[base] = z2_p;
            z2[base + 1] = _mm_movehl_ps(z2_p, z2_p);
            carry[base + 1] = yp;
            if REM == 3 {
                carry[base + 2] = _mm_movehl_ps(yp, yp);
            }
        }
        if REM == 1 || REM == 3 {
            z1[m - 1] = z1_s;
            z2[m - 1] = z2_s;
        }

        // Epilogue: drain the remaining `m - 1` pipelined frames and finalize every band's state.
        let last = m - 1;
        for d in 0..delay {
            let mut y_out = biquad_step_sse2(&bf[last], &mut z1[last], &mut z2[last], carry[last]);
            if apply_preamp {
                y_out = _mm_mul_ps(y_out, v_preamp);
            }
            store_stereo_sse2(&mut frames[n_frames - delay + d], y_out);
            for k in ((d + 1)..last).rev() {
                carry[k + 1] = biquad_step_sse2(&bf[k], &mut z1[k], &mut z2[k], carry[k]);
            }
        }

        for (k, &band) in active.iter().enumerate() {
            let (z1_l, z1_r) = unpack_stereo_sse2(z1[k]);
            let (z2_l, z2_r) = unpack_stereo_sse2(z2[k]);
            mem_l[band] = [z1_l, z2_l];
            mem_r[band] = [z1_r, z2_r];
        }
    }
}

fn process_steady_mono(
    samples: &mut [f32],
    filters: &[Biquad; BANDS.len()],
    mem: &mut [[f32; 2]; BANDS.len()],
    active: &[usize],
    preamp: f32,
) {
    if active.is_empty() {
        if preamp != 1.0 {
            for s in samples.iter_mut() {
                *s *= preamp;
            }
        }
        return;
    }
    let last = active.len() - 1;
    for (idx, &band) in active.iter().enumerate() {
        let f = filters[band];
        let (b0, b2, a1, a2) = (f.b0, f.b2, f.a1, f.a2);
        let [mut z1, mut z2] = mem[band];
        if idx == last && preamp != 1.0 {
            for sample in samples.iter_mut() {
                let x = *sample;
                let y = b0 * x + z1;
                z1 = a1 * (x - y) + z2;
                z2 = b2 * x - a2 * y;
                *sample = y * preamp;
            }
        } else {
            for sample in samples.iter_mut() {
                let x = *sample;
                let y = b0 * x + z1;
                z1 = a1 * (x - y) + z2;
                z2 = b2 * x - a2 * y;
                *sample = y;
            }
        }
        mem[band] = [z1, z2];
    }
}

fn make_band_trig(rate: u32) -> [(f64, f64); BANDS.len()] {
    let limit = f64::from(rate) * 0.45;
    std::array::from_fn(|band| {
        if BANDS[band] >= limit {
            (0.0, 0.0)
        } else {
            let w0 = 2.0 * PI * BANDS[band] / f64::from(rate);
            let (sin, cos) = w0.sin_cos();
            (-2.0 * cos, sin / (2.0 * Q))
        }
    })
}

fn make_grid_trig(rate: u32) -> [(f64, f64, f64, f64); GRID_LEN] {
    // 1000^(1/63): 64 points from 20 Hz to 20 kHz.
    const STEP: f64 = 1.115_884;
    let top = f64::from(rate) * 0.45;
    let mut hz: f64 = 20.0;
    std::array::from_fn(|_| {
        let clamped = hz.min(top);
        hz *= STEP;
        let w = 2.0 * PI * clamped / f64::from(rate);
        let [(s1, c1), (s2, c2)] = [w.sin_cos(), (2.0 * w).sin_cos()];
        (s1, c1, s2, c2)
    })
}

fn filters_from_trig(gains: Gains, band_trig: &[(f64, f64); BANDS.len()]) -> [Biquad; BANDS.len()] {
    std::array::from_fn(|band| Biquad::from_trig(band_trig[band], gains[band]))
}

/// Each gain moved up to `by` dB toward its target, landing on it exactly.
fn toward(from: Gains, to: Gains, by: f32) -> Gains {
    std::array::from_fn(|band| {
        let gap = to[band] - from[band];
        if gap.abs() <= by {
            to[band]
        } else {
            from[band] + by.copysign(gap)
        }
    })
}

/// The preamp that cancels the peak of the combined boost. Neighbouring
/// bands overlap and their boosts add, so the peak is found on a
/// sixth-octave grid from 20 Hz to below Nyquist.
fn headroom_cached(filters: &[Biquad], grid_trig: &[(f64, f64, f64, f64); GRID_LEN]) -> f32 {
    let peak = grid_trig
        .iter()
        .map(|&trig| response_trig(filters, trig))
        .fold(1.0, f64::max);
    (1.0 / peak) as f32
}

#[cfg(test)]
fn headroom(filters: &[Biquad], rate: u32) -> f32 {
    headroom_cached(filters, &make_grid_trig(rate))
}

/// The filters' combined gain at a precomputed `(sin(w), cos(w), sin(2w), cos(2w))`.
fn response_trig(filters: &[Biquad], (s1, c1, s2, c2): (f64, f64, f64, f64)) -> f64 {
    // H(e^jw) = (b0 + b1 e^-jw + b2 e^-2jw) / (1 + a1 e^-jw + a2 e^-2jw),
    // each part's magnitude squared.
    let part = |k0: f32, k1: f32, k2: f32| {
        let (k0, k1, k2) = (f64::from(k0), f64::from(k1), f64::from(k2));
        let (re, im) = (k0 + k1 * c1 + k2 * c2, k1 * s1 + k2 * s2);
        re * re + im * im
    };
    filters
        .iter()
        .filter(|f| !(f.b0 == 1.0 && f.b2 == f.a2))
        .map(|f| part(f.b0, f.a1, f.b2) / part(1.0, f.a1, f.a2))
        .product::<f64>()
        .sqrt()
}

#[cfg(test)]
fn response(filters: &[Biquad], hz: f64, rate: u32) -> f64 {
    let w = 2.0 * PI * hz / f64::from(rate);
    let [(s1, c1), (s2, c2)] = [w.sin_cos(), (2.0 * w).sin_cos()];
    response_trig(filters, (s1, c1, s2, c2))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FLAT: Gains = [0.0; BANDS.len()];

    fn tone(hz: f64, rate: u32, len: usize, level: f64) -> Vec<f32> {
        (0..len)
            .map(|i| ((2.0 * PI * hz * i as f64 / f64::from(rate)).sin() * level) as f32)
            .collect()
    }

    fn peak(samples: &[f32]) -> f32 {
        samples.iter().fold(0f32, |m, s| m.max(s.abs()))
    }

    #[test]
    fn bands_reach_their_gain() {
        for rate in [44_100, 48_000] {
            let db_at = |f, hz| 20.0 * response(&[f], hz, rate).log10();
            for db in [-12.0, 6.0] {
                for (band, &hz) in BANDS.iter().enumerate() {
                    let f = Biquad::new(band, db, rate);
                    assert!((db_at(f, hz) - f64::from(db)).abs() < 0.01, "{hz} Hz");
                }
                let mid = Biquad::new(5, db, rate);
                assert!(db_at(mid, 20.0).abs() < 0.1, "far bands untouched");
                assert!(db_at(mid, 20_000.0).abs() < 0.1);
            }
        }
    }

    #[test]
    fn off_and_flat_leave_samples_alone() {
        let mut eq = Equaliser::default();
        let mut samples = [0.5, -0.25, 0.125, 1.0];
        eq.process(&mut samples, 48_000, 2);
        assert_eq!(samples, [0.5, -0.25, 0.125, 1.0], "off");
        eq.set(Some(FLAT));
        eq.process(&mut samples, 48_000, 2);
        assert_eq!(samples, [0.5, -0.25, 0.125, 1.0], "flat runs no filters");
    }

    #[test]
    fn boosts_leave_headroom() {
        let mut eq = Equaliser::default();
        let mut gains = FLAT;
        (gains[1], gains[7]) = (20.0, -3.0);
        eq.set(Some(gains));
        // A long 62 Hz tone at full scale stays within it once settled.
        let mut samples = tone(62.0, 48_000, 48_000, 1.0);
        eq.process(&mut samples, 48_000, 1);
        let settled = peak(&samples[24_000..]);
        assert!(
            settled <= 1.05,
            "boost clamped to 12 dB and cancelled: {settled}"
        );
        assert!(
            settled > 0.7,
            "the boosted band stays near full scale: {settled}"
        );

        // Overlapping boosts add up, and the preamp covers their sum.
        for gains in [[12.0; BANDS.len()], PRESETS[1].1] {
            eq.set(Some(gains));
            let mut tones: Vec<f32> = (tone(63.0, 48_000, 96_000, 0.5).iter())
                .zip(tone(1_000.0, 48_000, 96_000, 0.5))
                .map(|(a, b)| a + b)
                .collect();
            eq.process(&mut tones, 48_000, 1);
            let settled = peak(&tones[48_000..]);
            assert!(settled <= 1.02, "{gains:?} peaks at {settled}");
        }
    }

    #[test]
    fn bands_past_nyquist_pass_through() {
        let mut eq = Equaliser::default();
        eq.set(Some(PRESETS[2].1));
        let mut tone = tone(1_000.0, 22_050, 22_050, 1.0);
        for block in tone.chunks_mut(480) {
            eq.process(block, 22_050, 1);
        }
        let peak = peak(&tone);
        assert!(
            peak <= 1.02,
            "the 16 kHz band stays stable at 22 kHz: {peak}"
        );
    }

    #[test]
    fn a_gain_change_glides() {
        let rate = 48_000;
        let mut samples = tone(1_000.0, rate, 9_600, 0.25);
        let mut eq = Equaliser::default();
        eq.set(Some(FLAT));
        // Up to the tone's peak, where a jump in level would show most.
        let (before, mut rest) = samples.split_at_mut(492);
        eq.process(before, rate, 1);
        // A 12 dB boost far below lowers the tone by as much, through the
        // preamp, fed in callbacks of uneven sizes.
        let mut gains = FLAT;
        gains[0] = 12.0;
        eq.set(Some(gains));
        for size in [441, 0, 100, 7].into_iter().cycle() {
            let (now, later) = rest.split_at_mut(size.min(rest.len()));
            eq.process(now, rate, 1);
            rest = later;
            if rest.is_empty() {
                break;
            }
        }
        let largest = samples
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0, f32::max);
        assert!(largest < 0.034, "no step: {largest}");
        // 12 dB takes 75 ms, 3,600 frames: halfway there at 1,800.
        let halfway = peak(&samples[492 + 1_776..492 + 1_824]);
        assert!((0.1..0.16).contains(&halfway), "{halfway}");
        assert_eq!(eq.playing, gains, "arrived");
        assert_eq!(eq.preamp, headroom(&eq.filters, rate));
        let after = peak(&samples[4_800..]);
        assert!((0.055..0.07).contains(&after), "{after}");
    }

    #[test]
    fn changing_gains_keeps_the_filters_memory() {
        let mut eq = Equaliser::default();
        let mut six = FLAT;
        six[0] = 6.0;
        eq.set(Some(six));
        let mut samples = vec![0.5f32; 4_800];
        eq.process(&mut samples, 48_000, 1);
        let memory = eq.memory;

        // Flat only between two callbacks: the filters never stopped.
        eq.set(Some(FLAT));
        eq.set(Some([-1.0; BANDS.len()]));
        eq.process(&mut [], 48_000, 1);
        assert_eq!(eq.memory, memory, "a passing 0 dB keeps the memory");

        // Off or flat, they glide there and then rest.
        for gains in [None, Some(FLAT)] {
            eq.set(Some(six));
            eq.process(&mut samples, 48_000, 1);
            eq.set(gains);
            eq.process(&mut samples[..32], 48_000, 1);
            assert!(eq.memory[0][0] != 0.0, "{gains:?} still gliding");
            // Arriving, then ringing out.
            eq.process(&mut samples, 48_000, 1);
            eq.process(&mut samples, 48_000, 1);
            let mut untouched = [0.5; 4];
            eq.process(&mut untouched, 48_000, 1);
            assert!(
                eq.memory.iter().flatten().all(|&z| z == 0.0),
                "{gains:?} leaves the filters at rest"
            );
            assert_eq!(untouched, [0.5; 4], "{gains:?} passes through");
        }
    }

    #[test]
    fn filters_each_channel_alike() {
        let tone = tone(100.0, 48_000, 4_800, 1.0);
        let mut mono = tone.clone();
        let mut stereo: Vec<f32> = tone.iter().flat_map(|&s| [s, s]).collect();
        let mut eq = Equaliser::default();
        eq.set(Some(PRESETS[4].1));
        eq.process(&mut mono, 48_000, 1);
        let mut eq = Equaliser::default();
        eq.set(Some(PRESETS[4].1));
        eq.process(&mut stereo, 48_000, 2);
        for (frame, &m) in stereo.as_chunks::<2>().0.iter().zip(&mono) {
            assert_eq!(*frame, [m, m]);
        }
    }

    #[test]
    fn stereo_simd_matches_mono_for_all_active_counts_and_sizes() {
        let rate = 48_000;
        let tone_l = tone(120.0, rate, 256, 0.7);
        let tone_r = tone(1_500.0, rate, 256, 0.4);
        for active_count in 1..=BANDS.len() {
            let mut gains = FLAT;
            for (b, slot) in gains.iter_mut().enumerate().take(active_count) {
                *slot = if b % 2 == 0 { 4.5 } else { -3.0 };
            }
            for n_frames in [1, 3, 4, 5, 9, 10, 11, 64, 128] {
                let mut eq_l = Equaliser::default();
                let mut eq_r = Equaliser::default();
                let mut eq_st = Equaliser::default();
                eq_l.set(Some(gains));
                eq_r.set(Some(gains));
                eq_st.set(Some(gains));
                // Settle past glide first so steady SIMD path is exercised.
                let mut warm_l = vec![0.25f32; 4_800];
                let mut warm_r = vec![-0.15f32; 4_800];
                let mut warm_st: Vec<f32> = warm_l
                    .iter()
                    .zip(&warm_r)
                    .flat_map(|(&l, &r)| [l, r])
                    .collect();
                eq_l.process(&mut warm_l, rate, 1);
                eq_r.process(&mut warm_r, rate, 1);
                eq_st.process(&mut warm_st, rate, 2);

                let mut ml = tone_l[..n_frames].to_vec();
                let mut mr = tone_r[..n_frames].to_vec();
                let mut st: Vec<f32> = ml.iter().zip(&mr).flat_map(|(&l, &r)| [l, r]).collect();
                eq_l.process(&mut ml, rate, 1);
                eq_r.process(&mut mr, rate, 1);
                eq_st.process(&mut st, rate, 2);
                for (idx, (frame, (&l, &r))) in st
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .zip(ml.iter().zip(&mr))
                    .enumerate()
                {
                    assert_eq!(
                        *frame,
                        [l, r],
                        "mismatch active={active_count} n_frames={n_frames} idx={idx}"
                    );
                }
            }
        }
    }

    #[test]
    fn turning_off_rings_out_without_a_click() {
        let rate = 48_000;
        let mut eq = Equaliser::default();
        let mut gains = FLAT;
        gains[0] = 12.0;
        eq.set(Some(gains));
        // The slowest band's ringing, at full scale, is the hardest to end.
        let mut samples = tone(31.0, rate, 96_000, 1.0);
        let (on, off) = samples.split_at_mut(48_000);
        for block in on.chunks_mut(480) {
            eq.process(block, rate, 1);
        }
        eq.set(None);
        for block in off.chunks_mut(480) {
            eq.process(block, rate, 1);
        }
        assert!(eq.memory.iter().flatten().all(|&z| z == 0.0), "at rest");
        // A 31 Hz sine moves at most 0.004 a sample, the glide adding little.
        let largest = (off.windows(2))
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0, f32::max);
        assert!(largest < 0.006, "no click: {largest}");
    }

    #[test]
    fn enters_resting_fast_path_once_flat_and_wakes_on_set() {
        let mut eq = Equaliser::default();
        assert!(eq.resting);
        let mut samples = [0.5f32; 8];
        eq.process(&mut samples, 48_000, 2);
        assert_eq!(samples, [0.5; 8]);
        assert!(eq.resting);

        let mut boost = FLAT;
        boost[0] = 6.0;
        eq.set(Some(boost));
        assert!(!eq.resting);
        eq.process(&mut [], 48_000, 2);
        assert!(!eq.resting, "empty slice leaves state untouched");

        let mut buf = vec![0.5f32; 9_600];
        eq.process(&mut buf, 48_000, 2);
        eq.set(None);
        eq.process(&mut buf, 48_000, 2);
        eq.process(&mut buf, 48_000, 2);
        eq.process(&mut samples, 48_000, 2);
        assert!(eq.resting, "back at rest after ring-out");
    }
}
