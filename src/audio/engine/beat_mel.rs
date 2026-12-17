//! Mel spectrogram matching torchaudio for the Beat This! model: 22,050 Hz mono,
//! 1,024-sample periodic Hann STFT hop 441, 128 Slaney mel bands, ln(1 + 1000x).

#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::*;
use std::sync::{LazyLock, OnceLock};

use super::{
    fft::RealFft,
    has_avx2_fma, periodic_hann,
    resample::{Kernel, PhaseCursor},
};

const RATE: f64 = 22_050.0;
const LENGTH: usize = 1_024;
const HALF: usize = LENGTH / 2;
const HOP: usize = 441;
/// Spent samples buffered before dropping from the front, keeping drops rare.
const SPENT: usize = 8_192;

/// Beat model input built incrementally as frames decode.
pub struct BeatMel {
    mel: Vec<f32>,
    resampler: Option<Resampler>,
    fft: &'static RealFft,
    /// Mono 22,050 Hz samples from `base` on, while a frame still reaches them.
    samples: Vec<f32>,
    base: usize,
    count: usize,
    next: usize,
    frame: [f32; LENGTH],
    real: [f32; HALF],
    imag: [f32; HALF],
    magnitudes: [f32; HALF + 1],
    use_avx2: bool,
    finished: bool,
}

impl BeatMel {
    pub const SECONDS: f64 = 30.0;
    pub const FRAMES_PER_SEC: f64 = RATE / HOP as f64;
    pub const WINDOW_FRAMES: usize = (Self::SECONDS * Self::FRAMES_PER_SEC) as usize;
    pub const BANDS: usize = 128;

    /// Sets up a spectrogram for about `seconds` of audio at `rate`.
    pub fn new(rate: f64, seconds: f64) -> Option<Self> {
        if !rate.is_finite() || rate <= 0.0 {
            return None;
        }
        let resampler = if (rate - RATE).abs() < 1e-9 {
            None
        } else {
            Some(Resampler::new(rate, RATE)?)
        };
        let cap_frames = ((seconds.max(0.0) * Self::FRAMES_PER_SEC) as usize) + 2;
        Some(Self {
            mel: Vec::with_capacity(cap_frames * Self::BANDS),
            resampler,
            fft: RealFft::shared(LENGTH),
            samples: Vec::with_capacity(SPENT + LENGTH + SPENT),
            base: 0,
            count: 0,
            next: 0,
            frame: [0.0; LENGTH],
            real: [0.0; HALF],
            imag: [0.0; HALF],
            magnitudes: [0.0; HALF + 1],
            use_avx2: has_avx2_fma(),
            finished: false,
        })
    }

    pub fn frames(&self) -> usize {
        self.mel.len() / Self::BANDS
    }

    #[cfg(test)]
    pub(super) fn mel(&self) -> &[f32] {
        &self.mel
    }

    /// Feeds interleaved `samples` with `channels` (1 or 2).
    #[cfg(test)]
    pub fn add(&mut self, samples: &[f32], channels: usize) {
        if samples.is_empty() || channels == 0 {
            return;
        }
        let frames = samples.len() / channels;
        if frames == 0 {
            return;
        }
        if channels == 1 {
            self.add_mono(&samples[..frames]);
            return;
        }
        let mut mono = vec![0.0; frames];
        super::downmix_mono(samples, channels, &mut mono);
        self.add_mono(&mono);
    }

    /// Feeds pre-mixed mono samples at the input rate so callers only downmix once.
    pub fn add_mono(&mut self, mono: &[f32]) {
        if self.finished || mono.is_empty() {
            return;
        }
        if let Some(mut resampler) = self.resampler.take() {
            resampler.add(mono, |chunk| self.take(chunk));
            self.resampler = Some(resampler);
        } else {
            self.take(mono);
        }
    }

    /// Flushes the resampler and emits final frames reflected past the end.
    pub fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        if let Some(mut resampler) = self.resampler.take() {
            resampler.finish(|chunk| self.take(chunk));
        }
        if self.count > 0 {
            while self.next <= self.count / HOP {
                self.transform(self.next);
                self.next += 1;
            }
        }
        // Release intermediate sample memory once all STFT frames have been produced.
        self.samples = Vec::new();
    }

    /// The model's 1,500 frames from `first`, zero-padded outside the audio.
    pub fn window(&self, first: isize) -> Vec<f32> {
        let bands = Self::BANDS;
        let mut input = vec![0.0f32; Self::WINDOW_FRAMES * bands];
        let from = first.max(0) as usize;
        let to = (first + Self::WINDOW_FRAMES as isize)
            .max(0)
            .min(self.frames() as isize) as usize;
        if from < to {
            let dst = (from as isize - first) as usize * bands;
            let len = (to - from) * bands;
            input[dst..dst + len].copy_from_slice(&self.mel[from * bands..to * bands]);
        }
        input
    }

    /// Consumes the spectrogram into a 1,500-frame window, reusing `self.mel` when `first >= 0`.
    pub fn into_window(mut self, first: isize) -> Vec<f32> {
        let bands = Self::BANDS;
        let target = Self::WINDOW_FRAMES * bands;
        if first == 0 {
            self.mel.resize(target, 0.0);
            return self.mel;
        }
        if first > 0 {
            let frames = self.frames();
            let from = first as usize;
            let to = from.saturating_add(Self::WINDOW_FRAMES).min(frames);
            if from < to {
                let start = from * bands;
                let end = to * bands;
                self.mel.copy_within(start..end, 0);
                self.mel.truncate(end - start);
            } else {
                self.mel.clear();
            }
            self.mel.resize(target, 0.0);
            return self.mel;
        }
        self.window(first)
    }

    fn take(&mut self, run: &[f32]) {
        self.samples.extend_from_slice(run);
        self.count += run.len();
        // Strictly less, as frame 0 reflects sample 512 too.
        while self.next * HOP + HALF < self.count {
            self.transform(self.next);
            self.next += 1;
        }
        let keep_from = (self.next * HOP).saturating_sub(HALF);
        let spent = keep_from.saturating_sub(self.base);
        if spent >= SPENT {
            self.samples.drain(..spent);
            self.base += spent;
        }
    }

    fn transform(&mut self, t: usize) {
        let first = (t * HOP) as isize - HALF as isize;
        let window = &*WINDOW;
        if first >= self.base as isize && (first as usize) + LENGTH <= self.count {
            let start = first as usize - self.base;
            let slice = &self.samples[start..start + LENGTH];
            #[cfg(target_arch = "x86_64")]
            if self.use_avx2 {
                // SAFETY: `self.use_avx2` checked `has_avx2_fma()`, and all three slices
                // hold `LENGTH` (1,024, multiple of 8) floats.
                unsafe { window_mul_avx2(slice, window, &mut self.frame) };
            } else {
                for ((dst, &s), &w) in self.frame.iter_mut().zip(slice).zip(window) {
                    *dst = s * w;
                }
            }
            #[cfg(not(target_arch = "x86_64"))]
            for ((dst, &s), &w) in self.frame.iter_mut().zip(slice).zip(window) {
                *dst = s * w;
            }
        } else {
            let (base, count) = (self.base, self.count);
            for (j, (dst, &w)) in self.frame.iter_mut().zip(window).enumerate() {
                let idx = reflected(first + j as isize, base, count) - base;
                *dst = self.samples[idx] * w;
            }
        }

        self.fft
            .forward(&self.frame, &mut self.real, &mut self.imag);
        #[cfg(target_arch = "x86_64")]
        if self.use_avx2 {
            // SAFETY: `self.use_avx2` checked `has_avx2_fma()`, `real`/`imag` hold `HALF`
            // (512, multiple of 8) floats, and `magnitudes` holds `HALF + 1` floats.
            unsafe { magnitudes_avx2(&self.real, &self.imag, &mut self.magnitudes) };
        } else {
            self.magnitudes[0] = self.real[0].abs();
            self.magnitudes[HALF] = self.imag[0].abs();
            for ((dst, &r), &i) in self.magnitudes[1..HALF]
                .iter_mut()
                .zip(&self.real[1..HALF])
                .zip(&self.imag[1..HALF])
            {
                *dst = (r * r + i * i).sqrt();
            }
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            self.magnitudes[0] = self.real[0].abs();
            self.magnitudes[HALF] = self.imag[0].abs();
            for ((dst, &r), &i) in self.magnitudes[1..HALF]
                .iter_mut()
                .zip(&self.real[1..HALF])
                .zip(&self.imag[1..HALF])
            {
                *dst = (r * r + i * i).sqrt();
            }
        }

        let filters = &*FILTERS;
        let mut bands = [0.0f32; Self::BANDS];
        for (band, dst) in bands.iter_mut().enumerate() {
            let bin = filters.bins[band];
            let count = filters.counts[band];
            let offset = filters.offsets[band];
            let mut sum = 0.0f32;
            for (&mag, &weight) in self.magnitudes[bin..bin + count]
                .iter()
                .zip(&filters.weights[offset..offset + count])
            {
                sum += mag * weight;
            }
            *dst = sum;
        }
        #[cfg(target_arch = "x86_64")]
        if self.use_avx2 {
            // SAFETY: `self.use_avx2` checked `has_avx2_fma()`, and `BANDS` (128) is a multiple of 8.
            unsafe { ln_1p_slice_avx2(&mut bands) };
        } else {
            for v in &mut bands {
                *v = v.ln_1p();
            }
        }
        #[cfg(not(target_arch = "x86_64"))]
        for v in &mut bands {
            *v = v.ln_1p();
        }
        self.mel.extend_from_slice(&bands);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn window_mul_avx2(src: &[f32], win: &[f32; LENGTH], dst: &mut [f32; LENGTH]) {
    debug_assert_eq!(src.len(), LENGTH);
    // SAFETY: caller verified AVX2, and all three slices have length `LENGTH` (multiple of 8).
    unsafe {
        let sp = src.as_ptr();
        let wp = win.as_ptr();
        let dp = dst.as_mut_ptr();
        let mut i = 0;
        while i < LENGTH {
            let v = _mm256_mul_ps(_mm256_loadu_ps(sp.add(i)), _mm256_loadu_ps(wp.add(i)));
            _mm256_storeu_ps(dp.add(i), v);
            i += 8;
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn magnitudes_avx2(real: &[f32; HALF], imag: &[f32; HALF], mags: &mut [f32; HALF + 1]) {
    // SAFETY: caller verified AVX2+FMA, `HALF` (512) is a multiple of 8, and `mags` has `HALF + 1`.
    unsafe {
        let rp = real.as_ptr();
        let ip = imag.as_ptr();
        let mp = mags.as_mut_ptr();
        let mut i = 0;
        while i < HALF {
            let r = _mm256_loadu_ps(rp.add(i));
            let im = _mm256_loadu_ps(ip.add(i));
            let sq = _mm256_fmadd_ps(r, r, _mm256_mul_ps(im, im));
            _mm256_storeu_ps(mp.add(i), _mm256_sqrt_ps(sq));
            i += 8;
        }
    }
    mags[0] = real[0].abs();
    mags[HALF] = imag[0].abs();
}

/// Vectorised `ln(1 + x)` for non-negative `x` accurate to ~1 ULP (<1e-6).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn ln_1p_slice_avx2(values: &mut [f32; BeatMel::BANDS]) {
    // SAFETY: caller verified AVX2+FMA, and `BeatMel::BANDS` (128) is a multiple of 8.
    unsafe {
        let one = _mm256_set1_ps(1.0);
        let ln2 = _mm256_set1_ps(std::f32::consts::LN_2);
        let c9 = _mm256_set1_ps(1.0 / 9.0);
        let c7 = _mm256_set1_ps(1.0 / 7.0);
        let c5 = _mm256_set1_ps(1.0 / 5.0);
        let c3 = _mm256_set1_ps(1.0 / 3.0);
        let round_bias = _mm256_set1_epi32(0x004a_fb0d);
        let exp_bias = _mm256_set1_epi32(127);
        let mant_mask = _mm256_set1_epi32(0x007f_ffff);
        let mant_base = _mm256_set1_epi32(0x3f35_04f3);

        let p = values.as_mut_ptr();
        let mut i = 0;
        while i < BeatMel::BANDS {
            let y = _mm256_add_ps(_mm256_loadu_ps(p.add(i)), one);
            let bits = _mm256_castps_si256(y);
            let adjusted = _mm256_add_epi32(bits, round_bias);
            let e = _mm256_sub_epi32(_mm256_srli_epi32::<23>(adjusted), exp_bias);
            let m_bits = _mm256_add_epi32(_mm256_and_si256(adjusted, mant_mask), mant_base);
            let m = _mm256_castsi256_ps(m_bits);
            let z = _mm256_div_ps(_mm256_sub_ps(m, one), _mm256_add_ps(m, one));
            let z2 = _mm256_mul_ps(z, z);
            let mut poly = _mm256_fmadd_ps(c9, z2, c7);
            poly = _mm256_fmadd_ps(poly, z2, c5);
            poly = _mm256_fmadd_ps(poly, z2, c3);
            poly = _mm256_fmadd_ps(poly, z2, one);
            let ln_m = _mm256_mul_ps(_mm256_add_ps(z, z), poly);
            let out = _mm256_fmadd_ps(_mm256_cvtepi32_ps(e), ln2, ln_m);
            _mm256_storeu_ps(p.add(i), out);
            i += 8;
        }
    }
}

/// Sample `i` reflected at both ends without repeating the edge sample.
fn reflected(i: isize, base: usize, count: usize) -> usize {
    let mut i = i.abs();
    let count = count as isize;
    if i >= count {
        i = 2 * (count - 1) - i;
    }
    i.clamp(base as isize, count - 1) as usize
}

/// Periodic Hann window divided by sqrt(1024), matching torchaudio's normalised STFT.
static WINDOW: LazyLock<[f32; LENGTH]> = LazyLock::new(|| {
    let inv_sqrt = 1.0 / (LENGTH as f64).sqrt();
    std::array::from_fn(|n| periodic_hann(n, LENGTH, inv_sqrt))
});

struct FilterBank {
    bins: [usize; BeatMel::BANDS],
    counts: [usize; BeatMel::BANDS],
    offsets: [usize; BeatMel::BANDS],
    weights: Vec<f32>,
}

/// Unnormalised Slaney mel triangles from 30 Hz to 11 kHz, matching torchaudio.
static FILTERS: LazyLock<FilterBank> = LazyLock::new(|| {
    let log_step = 6.4_f64.ln() / 27.0;
    let to_mel = |hz: f64| {
        if hz < 1_000.0 {
            hz * 3.0 / 200.0
        } else {
            15.0 + (hz / 1_000.0).ln() / log_step
        }
    };
    let to_hz = |m: f64| {
        if m < 15.0 {
            m * 200.0 / 3.0
        } else {
            1_000.0 * (log_step * (m - 15.0)).exp()
        }
    };
    let (low, high) = (to_mel(30.0), to_mel(11_000.0));
    let points: Vec<f64> = (0..=BeatMel::BANDS + 1)
        .map(|i| to_hz(low + (high - low) * i as f64 / (BeatMel::BANDS + 1) as f64))
        .collect();

    let mut bins = [0usize; BeatMel::BANDS];
    let mut counts = [0usize; BeatMel::BANDS];
    let mut offsets = [0usize; BeatMel::BANDS];
    let mut weights = Vec::new();
    for band in 0..BeatMel::BANDS {
        let (left, centre, right) = (points[band], points[band + 1], points[band + 2]);
        let start = weights.len();
        let mut first_bin = None;
        for bin in 0..=HALF {
            let f = (RATE / 2.0) * bin as f64 / HALF as f64;
            let w = ((f - left) / (centre - left))
                .min((right - f) / (right - centre))
                .max(0.0);
            if w > 0.0 {
                if first_bin.is_none() {
                    first_bin = Some(bin);
                }
                weights.push((w * 1_000.0) as f32);
            }
        }
        bins[band] = first_bin.unwrap_or(0);
        counts[band] = weights.len() - start;
        offsets[band] = start;
    }
    FilterBank {
        bins,
        counts,
        offsets,
        weights,
    }
});

enum ResamplerMode {
    /// Cached exact-phase polyphase table for common 48 kHz / 44.1 kHz -> 22.05 kHz inputs.
    Exact {
        kernel: &'static Kernel,
        cursor: PhaseCursor,
    },
    /// Generic linear-phase-interpolated fallback for uncommon input rates.
    Generic {
        ratio: f64,
        kernel: Kernel,
        out_index: u64,
    },
}

/// Zero-delay mono polyphase Kaiser-windowed sinc resampler.
pub(super) struct Resampler {
    mode: ResamplerMode,
    buf: Vec<f32>,
    base: usize,
    ended: bool,
    chunk: Vec<f32>,
}

const RESAMPLE_PHASES: usize = 128;
const RESAMPLE_CHUNK: usize = 4_096;

static KERNEL_48K: OnceLock<Kernel> = OnceLock::new();
static KERNEL_44K1: OnceLock<Kernel> = OnceLock::new();
static KERNEL_48K_16K: OnceLock<Kernel> = OnceLock::new();
static KERNEL_44K1_16K: OnceLock<Kernel> = OnceLock::new();
static KERNEL_48K_44K1: OnceLock<Kernel> = OnceLock::new();

impl Resampler {
    pub(super) fn new(from: f64, to: f64) -> Option<Self> {
        if !from.is_finite() || !to.is_finite() || from <= 0.0 || to <= 0.0 {
            return None;
        }
        let exact = |kernel: &'static Kernel, num: usize, den: usize| {
            let cursor = PhaseCursor {
                pos_whole: 0,
                phase: 0,
                step_whole: num / den,
                step_phase: num % den,
                phases: den,
            };
            (ResamplerMode::Exact { kernel, cursor }, kernel.taps)
        };
        let (mode, taps) = if (to - RATE).abs() < 1e-9 && (from - 48_000.0).abs() < 1e-9 {
            let kernel = KERNEL_48K.get_or_init(|| {
                let ratio = 48_000.0 / RATE;
                let cutoff = 0.95 * (RATE / 48_000.0);
                let half_width = (16.0_f64 * ratio).ceil() as usize;
                // 48,000 / 22,050 = 320 / 147 exact rational phases.
                Kernel::new_exact(147, 7.0, half_width, cutoff)
            });
            exact(kernel, 320, 147)
        } else if (to - RATE).abs() < 1e-9 && (from - 44_100.0).abs() < 1e-9 {
            let kernel = KERNEL_44K1.get_or_init(|| {
                let cutoff = 0.95 * (RATE / 44_100.0);
                // 44,100 / 22,050 = 2 / 1: single symmetric phase (half_width = 16 * 2 = 32).
                Kernel::new_exact(1, 7.0, 32, cutoff)
            });
            exact(kernel, 2, 1)
        } else if (to - 16_000.0).abs() < 1e-9 && (from - 48_000.0).abs() < 1e-9 {
            let kernel = KERNEL_48K_16K.get_or_init(|| {
                let cutoff = 0.95 * (16_000.0 / 48_000.0);
                // 48,000 / 16,000 = 3 / 1 exact decimation.
                Kernel::new_exact(1, 7.0, 48, cutoff)
            });
            exact(kernel, 3, 1)
        } else if (to - 16_000.0).abs() < 1e-9 && (from - 44_100.0).abs() < 1e-9 {
            let kernel = KERNEL_44K1_16K.get_or_init(|| {
                let ratio = 44_100.0 / 16_000.0;
                let cutoff = 0.95 * (16_000.0 / 44_100.0);
                let half_width = (16.0_f64 * ratio).ceil() as usize;
                // 44,100 / 16,000 = 441 / 160 exact rational phases.
                Kernel::new_exact(160, 7.0, half_width, cutoff)
            });
            exact(kernel, 441, 160)
        } else if (to - 44_100.0).abs() < 1e-9 && (from - 48_000.0).abs() < 1e-9 {
            let kernel = KERNEL_48K_44K1.get_or_init(|| {
                let ratio = 48_000.0 / 44_100.0;
                let cutoff = 0.95 * (44_100.0 / 48_000.0);
                let half_width = (16.0_f64 * ratio).ceil() as usize;
                // 48,000 / 44,100 = 160 / 147 exact rational phases.
                Kernel::new_exact(147, 7.0, half_width, cutoff)
            });
            exact(kernel, 160, 147)
        } else {
            let ratio = from / to;
            let cutoff = 0.95 * (to / from).min(1.0);
            let half_width = (16.0 * ratio.max(1.0)).ceil() as usize;
            let kernel = Kernel::new(RESAMPLE_PHASES, 7.0, half_width, cutoff);
            let taps = kernel.taps;
            (
                ResamplerMode::Generic {
                    ratio,
                    kernel,
                    out_index: 0,
                },
                taps,
            )
        };
        Some(Self {
            mode,
            buf: Vec::with_capacity(SPENT + taps),
            base: 0,
            ended: false,
            chunk: Vec::with_capacity(RESAMPLE_CHUNK),
        })
    }

    pub(super) fn add(&mut self, samples: &[f32], mut sink: impl FnMut(&[f32])) {
        if self.ended || samples.is_empty() {
            return;
        }
        self.buf.extend_from_slice(samples);
        let base_isize = self.base as isize;
        let total = (self.base + self.buf.len()) as isize;
        let keep_from = match &mut self.mode {
            ResamplerMode::Exact { kernel, cursor } => {
                let half = kernel.half_width as isize;
                let taps = kernel.taps as isize;

                // Leading boundary frames (only near the very start of the stream).
                loop {
                    let first = cursor.pos_whole as isize + 1 - half;
                    if first >= base_isize || first + taps > total {
                        break;
                    }
                    let sample = kernel.mono_exact(cursor.phase, first, self.base, &self.buf);
                    self.chunk.push(sample);
                    cursor.advance();
                    if self.chunk.len() == RESAMPLE_CHUNK {
                        sink(&self.chunk);
                        self.chunk.clear();
                    }
                }

                // Steady-state interior: zero bounds checks, zero clamping, branchless AVX2.
                loop {
                    let first = cursor.pos_whole as isize + 1 - half;
                    if first < base_isize || first + taps > total {
                        break;
                    }
                    let room = RESAMPLE_CHUNK - self.chunk.len();
                    kernel.emit_mono_exact_interior(
                        &self.buf,
                        self.base,
                        cursor,
                        room,
                        &mut self.chunk,
                    );
                    if self.chunk.len() == RESAMPLE_CHUNK {
                        sink(&self.chunk);
                        self.chunk.clear();
                    }
                }
                if !self.chunk.is_empty() {
                    sink(&self.chunk);
                    self.chunk.clear();
                }

                (cursor.pos_whole as isize + 1 - half).max(0) as usize
            }
            ResamplerMode::Generic {
                ratio,
                kernel,
                out_index,
            } => {
                let half = kernel.half_width as isize;
                let taps = kernel.taps as isize;

                loop {
                    let pos = *out_index as f64 * *ratio;
                    let whole = pos.floor() as isize;
                    let first = whole + 1 - half;
                    if first + taps > total {
                        break;
                    }
                    let sample = kernel.mono(pos - whole as f64, first, self.base, &self.buf);
                    self.chunk.push(sample);
                    *out_index += 1;
                    if self.chunk.len() == RESAMPLE_CHUNK {
                        sink(&self.chunk);
                        self.chunk.clear();
                    }
                }
                if !self.chunk.is_empty() {
                    sink(&self.chunk);
                    self.chunk.clear();
                }

                let next_pos = *out_index as f64 * *ratio;
                (next_pos.floor() as isize + 1 - half).max(0) as usize
            }
        };

        let spent = keep_from.saturating_sub(self.base).min(self.buf.len());
        if spent >= SPENT {
            self.buf.drain(..spent);
            self.base += spent;
        }
    }

    pub(super) fn finish(&mut self, mut sink: impl FnMut(&[f32])) {
        if self.ended {
            return;
        }
        self.ended = true;
        let total = self.base + self.buf.len();
        match &mut self.mode {
            ResamplerMode::Exact { kernel, cursor } => {
                let half = kernel.half_width as isize;
                while cursor.pos_whole < total {
                    let first = cursor.pos_whole as isize + 1 - half;
                    let sample = kernel.mono_exact(cursor.phase, first, self.base, &self.buf);
                    self.chunk.push(sample);
                    cursor.advance();
                    if self.chunk.len() == RESAMPLE_CHUNK {
                        sink(&self.chunk);
                        self.chunk.clear();
                    }
                }
            }
            ResamplerMode::Generic {
                ratio,
                kernel,
                out_index,
            } => {
                let half = kernel.half_width as isize;
                while (*out_index as f64 * *ratio) < total as f64 {
                    let pos = *out_index as f64 * *ratio;
                    let whole = pos.floor() as isize;
                    let first = whole + 1 - half;
                    let sample = kernel.mono(pos - whole as f64, first, self.base, &self.buf);
                    self.chunk.push(sample);
                    *out_index += 1;
                    if self.chunk.len() == RESAMPLE_CHUNK {
                        sink(&self.chunk);
                        self.chunk.clear();
                    }
                }
            }
        }
        if !self.chunk.is_empty() {
            sink(&self.chunk);
            self.chunk.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::f64::consts::TAU;

    use super::*;

    fn mel(samples: &[f32], rate: f64) -> BeatMel {
        let mut m = BeatMel::new(rate, samples.len() as f64 / rate).unwrap();
        // Uneven chunks, as decoders hand them over.
        for chunk in samples.chunks(1_001) {
            m.add(chunk, 1);
        }
        m.finish();
        m
    }

    #[test]
    fn matches_torchaudio() {
        let mut x: Vec<f64> = (0..44_100)
            .map(|n| {
                0.5 * (TAU * 440.0 * n as f64 / 22_050.0).sin()
                    + 0.3 * (TAU * 3_000.0 * n as f64 / 22_050.0 + 0.5).sin()
            })
            .collect();
        for k in 0..4 {
            x[k * 11_025] += 0.8;
        }
        let samples: Vec<f32> = x.into_iter().map(|v| v as f32).collect();
        let found = mel(&samples, 22_050.0);
        assert_eq!(found.frames(), 101);
        // torchaudio reference values from BeatMelTests.swift.
        let want: [(usize, [f32; 6]); 4] = [
            (0, [5.84059, 6.45973, 1.69928, 4.75994, 4.37785, 5.58529]),
            (1, [2.81598, 3.38614, 0.51029, 1.85877, 1.54367, 2.59516]),
            (50, [3.39872, 3.42979, 3.48117, 4.13493, 5.08399, 5.79484]),
            (100, [5.75, 6.40844, 3.54581, 4.11611, 4.46946, 4.19559]),
        ];
        for (frame, values) in want {
            for (band, value) in [0, 10, 40, 64, 100, 127].into_iter().zip(values) {
                let at = found.mel()[frame * BeatMel::BANDS + band];
                assert!(
                    (at - value).abs() < 1e-3,
                    "frame {frame}, band {band}: got {at}, want {value}"
                );
            }
        }
        let sum: f64 = found.mel().iter().map(|&v| f64::from(v)).sum();
        assert!((sum - 13_635.39453125).abs() < 13.6, "sum {sum}");
    }

    #[test]
    fn pads_a_window_from_before_its_first_frame() {
        let samples: Vec<f32> = (0..22_050)
            .map(|n| (TAU * 440.0 * n as f64 / 22_050.0).sin() as f32)
            .collect();
        let found = mel(&samples, 22_050.0);
        assert!(found.frames() > 0);
        let input = found.window(-3);
        let lead = 3 * BeatMel::BANDS;
        let end = lead + found.mel().len();
        assert_eq!(input.len(), BeatMel::WINDOW_FRAMES * BeatMel::BANDS);
        assert!(input[..lead].iter().all(|&v| v == 0.0));
        assert_eq!(&input[lead..end], found.mel());
        assert!(input[end..].iter().all(|&v| v == 0.0));

        let expected_zero = found.window(0);
        let expected_neg = found.window(-3);
        let expected_pos = found.window(5);
        let expected_past = found.window(10_000);
        assert_eq!(mel(&samples, 22_050.0).into_window(0), expected_zero);
        assert_eq!(mel(&samples, 22_050.0).into_window(-3), expected_neg);
        assert_eq!(mel(&samples, 22_050.0).into_window(5), expected_pos);
        assert_eq!(mel(&samples, 22_050.0).into_window(10_000), expected_past);
    }

    #[test]
    fn resamples_with_no_delay() {
        let clicks = [0.1, 0.35, 0.6, 0.85];
        for (from, to) in [
            (44_100.0, 22_050.0),
            (48_000.0, 22_050.0),
            (48_000.0, 16_000.0),
            (44_100.0, 16_000.0),
            (48_000.0, 44_100.0),
        ] {
            let mut resampler = Resampler::new(from, to).unwrap();
            let mut input = vec![0.0f32; from as usize];
            for t in clicks {
                input[(t * from).round() as usize] = 1.0;
            }
            let mut output = Vec::new();
            for chunk in input.chunks(1_001) {
                resampler.add(chunk, |run| output.extend_from_slice(run));
            }
            resampler.finish(|run| output.extend_from_slice(run));
            assert!(
                output.len() > (to as usize) * 9 / 10,
                "{from}->{to} Hz: {} out",
                output.len()
            );
            for t in clicks {
                let at = (t * to).round() as usize;
                let peak = (at - 20..=at + 20)
                    .max_by(|&a, &b| output[a].abs().total_cmp(&output[b].abs()))
                    .unwrap();
                assert!(
                    peak.abs_diff(at) <= 1,
                    "{from}->{to} Hz: click at {t} s peaks at {peak}, not {at}"
                );
            }
        }
    }

    #[test]
    fn puts_a_click_in_its_frame_after_resampling() {
        let rate = 44_100.0;
        let mut samples = vec![0.0f32; (2.0 * rate) as usize];
        for t in [0.5, 1.02] {
            samples[(t * rate) as usize] = 1.0;
        }
        let found = mel(&samples, rate);
        let loudness: Vec<f32> = (0..found.frames())
            .map(|f| {
                found.mel()[f * BeatMel::BANDS..(f + 1) * BeatMel::BANDS]
                    .iter()
                    .sum()
            })
            .collect();
        let mut indices: Vec<usize> = (0..loudness.len()).collect();
        indices.sort_by(|&a, &b| loudness[b].total_cmp(&loudness[a]));
        let mut loudest: Vec<usize> = indices.into_iter().take(2).collect();
        loudest.sort_unstable();
        assert_eq!(loudest, [25, 51]);
    }

    #[test]
    fn resamples_large_chunks_from_low_rates_without_dropping_frames() {
        // 8,192-frame chunks at 16 kHz expand well past the 4,096-frame internal output chunk.
        let rate = 16_000.0;
        let mut resampler = Resampler::new(rate, 22_050.0).unwrap();
        let mut input = vec![0.0f32; 16_384];
        input[12_000] = 1.0;
        let mut output = Vec::new();
        for chunk in input.chunks(8_192) {
            resampler.add(chunk, |run| output.extend_from_slice(run));
        }
        resampler.finish(|run| output.extend_from_slice(run));
        let len_after_finish = output.len();
        // Extra calls after finish are ignored cleanly.
        resampler.finish(|run| output.extend_from_slice(run));
        resampler.add(&[1.0; 64], |run| output.extend_from_slice(run));
        assert_eq!(output.len(), len_after_finish);

        let expected = (input.len() as f64 * 22_050.0 / rate).round() as usize;
        assert!(
            output.len().abs_diff(expected) <= 64,
            "got {} frames, expected {expected}",
            output.len()
        );
        let at = (12_000.0 * 22_050.0 / rate).round() as usize;
        let peak = (at - 20..=at + 20)
            .max_by(|&a, &b| output[a].abs().total_cmp(&output[b].abs()))
            .unwrap();
        assert!(peak.abs_diff(at) <= 2, "click peaked at {peak}, not {at}");
    }

    #[test]
    fn finish_releases_sample_buffer_and_ignores_late_audio() {
        let mut bm = BeatMel::new(22_050.0, 1.0).unwrap();
        bm.add_mono(&vec![0.25; 4_410]);
        bm.finish();
        let frames = bm.frames();
        assert_eq!(bm.samples.capacity(), 0);
        bm.add_mono(&vec![0.5; 4_410]);
        bm.finish();
        assert_eq!(bm.frames(), frames);
    }
}
