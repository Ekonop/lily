//! Spectral pitch-class and tuning meter, Krumhansl key correlation, and Camelot harmony.

use std::{
    f32::consts::{PI as PI32, TAU as TAU32},
    fmt,
    sync::{LazyLock, OnceLock},
};

use serde::{Deserialize, Serialize};

use super::{SILENCE, automix::vertex, fft::RealFft, periodic_hann};

/// Best key must beat the runner-up on another Camelot wheel number by this much.
const MARGIN: f32 = 0.05;
/// Weak profiles can't pass on a lucky margin alone.
const MIN_CORRELATION: f32 = 0.45;
/// Minimum chroma spread over its mean; noise sits near 0.2, keyed music starts at 0.24.
const FLATNESS: f32 = 0.22;
/// Maximum cents off a whole semitone before two tracks count as detuned.
const MAX_DETUNE: f64 = 35.0;

const NAMES: [&str; 12] = [
    "C", "C#", "D", "Eb", "E", "F", "F#", "G", "Ab", "A", "Bb", "B",
];

#[derive(Deserialize)]
struct RawTone {
    chroma: Vec<f32>,
    cents: f32,
}

/// Tonal evidence of a window kept on disk so profiles and thresholds stay tuneable.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawTone")]
pub struct Tone {
    /// Twelve pitch classes from C, normalised so the strongest is 1.
    pub chroma: [f32; 12],
    /// Tuning offset from concert pitch in cents, roughly -50..50.
    pub cents: f32,
}

impl TryFrom<RawTone> for Tone {
    type Error = &'static str;

    fn try_from(raw: RawTone) -> Result<Self, Self::Error> {
        let chroma: [f32; 12] = raw
            .chroma
            .try_into()
            .map_err(|_| "chroma must hold 12 pitch classes")?;
        if !sane(&chroma, raw.cents) {
            return Err("tone values must be finite and in range");
        }
        Ok(Self {
            chroma,
            cents: raw.cents,
        })
    }
}

/// Finite, non-negative chroma and a tuning offset within a semitone.
fn sane(chroma: &[f32; 12], cents: f32) -> bool {
    cents.is_finite() && cents.abs() <= 100.0 && chroma.iter().all(|&v| v.is_finite() && v >= 0.0)
}

/// Best of the 24 Krumhansl keys with its confidence and tuning offset.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Key {
    pub tonic: usize,
    pub minor: bool,
    pub confident: bool,
    pub cents: f32,
}

impl Key {
    /// Human-readable key name for logs, with `?` when unsure.
    pub fn name(key: Option<Self>) -> String {
        let Some(key) = key else {
            return "no key".to_owned();
        };
        let suffix = match (key.minor, key.confident) {
            (true, true) => "m",
            (true, false) => "m?",
            (false, true) => "",
            (false, false) => "?",
        };
        format!("{}{suffix}", NAMES[key.tonic % 12])
    }
}

/// Harmonic relationship between an outgoing key and an incoming one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Harmony {
    Unknown,
    Agree,
    Apart,
    Detuned,
}

impl fmt::Display for Harmony {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unknown => "unknown",
            Self::Agree => "agree",
            Self::Apart => "apart",
            Self::Detuned => "detuned",
        })
    }
}

/// Centred unit-length profiles so a dot product gives Pearson correlation.
static SHAPES: LazyLock<[[f32; 12]; 2]> = LazyLock::new(|| [unit(Tone::MAJOR), unit(Tone::MINOR)]);

impl Tone {
    /// Krumhansl major and minor key profiles, tonic first.
    pub const MAJOR: [f32; 12] = [
        6.35, 2.23, 3.48, 2.33, 4.38, 4.09, 2.52, 5.19, 2.39, 3.66, 2.29, 2.88,
    ];
    pub const MINOR: [f32; 12] = [
        6.33, 2.68, 3.52, 5.38, 2.60, 3.53, 2.54, 4.75, 3.98, 2.69, 3.34, 3.17,
    ];

    /// Best of the 24 keys by Pearson correlation with the profiles, or `None` if malformed.
    pub fn key(&self) -> Option<Key> {
        if !sane(&self.chroma, self.cents) {
            return None;
        }
        // Correlation ignores flatness, so noise would still pick a key without a spread check.
        let mean = self.chroma.iter().sum::<f32>() / 12.0;
        let spread = (self
            .chroma
            .iter()
            .map(|&v| (v - mean) * (v - mean))
            .sum::<f32>()
            / 12.0)
            .sqrt();
        let x = unit(self.chroma);
        let shapes = &*SHAPES;
        let mut r = [0.0f32; 24];
        for (index, slot) in r.iter_mut().enumerate() {
            let shape = &shapes[index / 12];
            let tonic = index % 12;
            let mut dot = 0.0f32;
            for i in 0..12 {
                dot += x[i] * shape[(i + 12 - tonic) % 12];
            }
            *slot = dot;
        }
        let mut found = 0usize;
        for i in 1..24 {
            if r[i] > r[found] {
                found = i;
            }
        }
        let wheel = camelot((found % 12) as i32, found >= 12);
        // Relative major/minor share the same notes, so only other wheel numbers compete.
        let second = (0..24)
            .filter(|&i| camelot((i % 12) as i32, i >= 12) != wheel)
            .map(|i| r[i])
            .fold(f32::NEG_INFINITY, f32::max);
        Some(Key {
            tonic: found % 12,
            minor: found >= 12,
            confident: r[found] >= MIN_CORRELATION
                && r[found] - second >= MARGIN
                && spread > FLATNESS * mean,
            cents: self.cents,
        })
    }
}

/// Camelot wheel position (fifths round the circle, minor mapped to its relative major).
fn camelot(tonic: i32, minor: bool) -> i32 {
    ((tonic.rem_euclid(12) + if minor { 3 } else { 0 }) * 7) % 12
}

fn unit(v: [f32; 12]) -> [f32; 12] {
    let mean = v.iter().sum::<f32>() / 12.0;
    let centred = v.map(|x| x - mean);
    let len = centred.iter().map(|&x| x * x).sum::<f32>().sqrt();
    if len > 0.0 {
        centred.map(|x| x / len)
    } else {
        centred
    }
}

/// Compares two confident keys: detuned if off a whole semitone past `MAX_DETUNE`,
/// else agree within one Camelot step (or relative), apart further.
pub fn harmony(out: Option<Key>, next: Option<Key>) -> Harmony {
    let (Some(out), Some(next)) = (out, next) else {
        return Harmony::Unknown;
    };
    if !out.confident || !next.confident {
        return Harmony::Unknown;
    }
    let shift = (f64::from(out.cents) - f64::from(next.cents)) / 100.0;
    if !shift.is_finite() || shift.abs() >= 100.0 {
        return Harmony::Unknown;
    }
    let semitones = shift.round();
    if (shift - semitones).abs() * 100.0 > MAX_DETUNE {
        return Harmony::Detuned;
    }
    let steps = (camelot(out.tonic as i32 + semitones as i32, out.minor)
        - camelot(next.tonic as i32, next.minor))
    .abs();
    let agrees = if out.minor == next.minor {
        steps.min(12 - steps) <= 1
    } else {
        steps == 0
    };
    if agrees {
        Harmony::Agree
    } else {
        Harmony::Apart
    }
}

struct SharedPlan {
    fft: &'static RealFft,
    window: Vec<f32>,
}

// Cap the tone FFT at 16,384 samples by decimating inputs over 48 kHz.
const FFT_LEN: usize = 1 << 14;
const MAX_ANALYSIS_RATE: f64 = 48_000.0;
const SILENCE_SQ: f32 = SILENCE * SILENCE;

static PLAN: OnceLock<SharedPlan> = OnceLock::new();

static CENT_TURNS: LazyLock<[(f32, f32); 100]> = LazyLock::new(|| {
    std::array::from_fn(|c| {
        let (sin, cos) = (TAU32 * c as f32 / 100.0).sin_cos();
        (cos, sin)
    })
});

/// Spectral peaks from 50 Hz to 3 kHz folded into 1,200 cent-wide pitch bins.
pub(super) struct ToneMeter {
    length: usize,
    fft: &'static RealFft,
    low: usize,
    high: usize,
    /// Pitch bin offset so FFT bin `k` lands at `1200 * log2(k) + offset`.
    offset: f32,
    window: &'static [f32],
    samples: Vec<f32>,
    windowed: Vec<f32>,
    real: Vec<f32>,
    imag: Vec<f32>,
    mag2: Vec<f32>,
    frame_bins: [f32; Self::BINS],
    total: [f32; Self::BINS],
    filled: usize,
    decimate: usize,
    dec_sum: f32,
    dec_count: usize,
}

impl ToneMeter {
    const BINS: usize = 1_200;

    pub(super) fn new(rate: f64) -> Option<Self> {
        if !rate.is_finite() || rate < 1_000.0 {
            return None;
        }
        // Decimate >48 kHz rates into <=48 kHz so bins stay <=3 Hz apart with a 16,384 FFT.
        let decimate = if rate > MAX_ANALYSIS_RATE {
            let factor = (rate / MAX_ANALYSIS_RATE).ceil();
            if !factor.is_finite() || factor > 1_024.0 {
                return None;
            }
            factor as usize
        } else {
            1
        };
        let eff_rate = rate / decimate as f64;
        let length = FFT_LEN;
        let low = ((50.0 * length as f64 / eff_rate) as usize).max(2);
        let high = ((3_000.0 * length as f64 / eff_rate) as usize).min(length / 2 - 2);
        if low >= high {
            return None;
        }
        let plan = Self::shared_plan();
        let offset = (6_900.0 + 1_200.0 * (eff_rate / length as f64 / 440.0).log2()) as f32;
        let half = length / 2;
        Some(Self {
            length,
            fft: plan.fft,
            low,
            high,
            offset,
            window: &plan.window,
            samples: vec![0.0; length],
            windowed: vec![0.0; length],
            real: vec![0.0; half],
            imag: vec![0.0; half],
            mag2: vec![0.0; high + 2],
            frame_bins: [0.0; Self::BINS],
            total: [0.0; Self::BINS],
            filled: 0,
            decimate,
            dec_sum: 0.0,
            dec_count: 0,
        })
    }

    fn shared_plan() -> &'static SharedPlan {
        PLAN.get_or_init(|| {
            // Scaled so a full-scale sine peaks at 1.0 under an unscaled DFT.
            let window = (0..FFT_LEN)
                .map(|n| periodic_hann(n, FFT_LEN, 4.0 / FFT_LEN as f64))
                .collect();
            SharedPlan {
                fft: RealFft::shared(FFT_LEN),
                window,
            }
        })
    }

    /// Feeds interleaved `samples` with `channels` (1 or 2).
    #[cfg(test)]
    pub(super) fn add(&mut self, samples: &[f32], channels: usize) {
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
        let mut mono = vec![0.0; frames.min(8_192)];
        for chunk in samples[..frames * channels].chunks(mono.len() * channels) {
            let n = chunk.len() / channels;
            super::downmix_mono(chunk, channels, &mut mono[..n]);
            self.add_mono(&mono[..n]);
        }
    }

    /// Feeds pre-mixed mono samples so callers only downmix each decoded chunk once.
    pub(super) fn add_mono(&mut self, mono: &[f32]) {
        if mono.is_empty() {
            return;
        }
        let half = self.length / 2;
        if self.decimate == 1 {
            let mut done = 0;
            while done < mono.len() {
                let run = (mono.len() - done).min(self.length - self.filled);
                self.samples[self.filled..self.filled + run]
                    .copy_from_slice(&mono[done..done + run]);
                done += run;
                self.filled += run;
                if self.filled == self.length {
                    self.transform();
                    self.samples.copy_within(half..self.length, 0);
                    self.filled = half;
                }
            }
            return;
        }
        // Boxcar-average `decimate` samples at a time to suppress high-frequency aliasing.
        let inv = 1.0 / self.decimate as f32;
        for &s in mono {
            self.dec_sum += s;
            self.dec_count += 1;
            if self.dec_count == self.decimate {
                self.samples[self.filled] = self.dec_sum * inv;
                self.dec_sum = 0.0;
                self.dec_count = 0;
                self.filled += 1;
                if self.filled == self.length {
                    self.transform();
                    self.samples.copy_within(half..self.length, 0);
                    self.filled = half;
                }
            }
        }
    }

    /// Computes tuning and normalised chroma from accumulated frames, or `None` if silent.
    pub(super) fn tone(&self) -> Option<Tone> {
        let mut loudest = 0.0f32;
        for &weight in &self.total {
            if !weight.is_finite() {
                return None;
            }
            if weight > loudest {
                loudest = weight;
            }
        }
        if loudest <= 0.0 {
            return None;
        }
        // Normalise up front so huge finite peaks never overflow `x`, `y`, or `chroma` to NaN.
        let inv_loudest = 1.0 / loudest;
        let turns = &*CENT_TURNS;
        let (mut x, mut y) = (0.0f32, 0.0f32);
        for (c, &(cos, sin)) in turns.iter().enumerate() {
            let mut folded = 0.0f32;
            for octave in 0..12 {
                folded += self.total[octave * 100 + c] * inv_loudest;
            }
            x += folded * cos;
            y += folded * sin;
        }
        let turn = y.atan2(x) / TAU32;
        if !turn.is_finite() {
            return None;
        }
        let shift = if turn >= 0.5 { turn - 1.0 } else { turn };
        let mut chroma = [0.0f32; 12];
        for (b, &weight) in self.total.iter().enumerate() {
            let semitones = b as f32 / 100.0 - shift;
            let nearest = semitones.round();
            let w = (PI32 * (semitones - nearest)).cos();
            chroma[(nearest as i32).rem_euclid(12) as usize] += w * w * weight * inv_loudest;
        }
        let mut strongest = 0.0f32;
        for &c in &chroma {
            if !c.is_finite() {
                return None;
            }
            if c > strongest {
                strongest = c;
            }
        }
        if strongest > 0.0 {
            for c in &mut chroma {
                *c /= strongest;
            }
        }
        Some(Tone {
            chroma,
            cents: shift * 100.0,
        })
    }

    /// Accumulates one 50%-overlapped frame, peak-weighted so quiet tails barely sway the key.
    fn transform(&mut self) {
        for ((dst, &s), &w) in self.windowed.iter_mut().zip(&self.samples).zip(self.window) {
            *dst = s * w;
        }
        self.fft
            .forward(&self.windowed, &mut self.real, &mut self.imag);

        let mut top2 = 0.0f32;
        for k in (self.low - 1)..=(self.high + 1) {
            let (r, i) = (self.real[k], self.imag[k]);
            let m2 = r * r + i * i;
            if !m2.is_finite() {
                return;
            }
            self.mag2[k] = m2;
            if k >= self.low && k <= self.high && m2 > top2 {
                top2 = m2;
            }
        }
        if top2 <= SILENCE_SQ {
            return;
        }
        let quiet2 = top2 * 1e-4;
        for k in self.low..=self.high {
            let m2 = self.mag2[k];
            if m2 <= quiet2 || m2 <= self.mag2[k - 1] || m2 < self.mag2[k + 1] {
                continue;
            }
            let m = m2.sqrt();
            let q = vertex(
                f64::from((self.mag2[k - 1].sqrt() + 1e-12).ln()),
                f64::from(m.ln()),
                f64::from((self.mag2[k + 1].sqrt() + 1e-12).ln()),
            ) as f32;
            let bin = ((1_200.0 * (k as f32 + q).log2() + self.offset).round() as i32)
                .rem_euclid(Self::BINS as i32) as usize;
            self.frame_bins[bin] += m;
        }
        let sum: f32 = self.frame_bins.iter().sum();
        if !sum.is_finite() || sum <= 0.0 {
            self.frame_bins.fill(0.0);
            return;
        }
        let scale = top2.sqrt() / sum;
        for (tot, bin) in self.total.iter_mut().zip(&mut self.frame_bins) {
            *tot += *bin * scale;
            *bin = 0.0;
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::f64::consts::TAU;

    use super::*;

    const RATE: f64 = 48_000.0;

    /// A tone whose chroma is the Krumhansl profile of its key.
    pub(in crate::audio::engine) fn key_tone(tonic: usize, minor: bool, cents: f32) -> Tone {
        let profile = if minor { Tone::MINOR } else { Tone::MAJOR };
        Tone {
            chroma: std::array::from_fn(|i| profile[(i + 12 - tonic) % 12]),
            cents,
        }
    }

    pub(in crate::audio::engine) fn flat_tone() -> Tone {
        Tone {
            chroma: [1.0; 12],
            cents: 0.0,
        }
    }

    fn measured(samples: &[f32], rate: f64) -> Option<Tone> {
        let mut meter = ToneMeter::new(rate)?;
        for chunk in samples.chunks(1_001) {
            meter.add(chunk, 1);
        }
        meter.tone()
    }

    fn pair_harmony(out: Option<&Tone>, next: Option<&Tone>) -> Harmony {
        harmony(out.and_then(Tone::key), next.and_then(Tone::key))
    }

    /// C, F, G, C major triads for 2.5 s each, sharp by `cents` and scaled by `speed`.
    fn cadence(cents: f64, speed: f64, rate: f64) -> Vec<f32> {
        let chords: [[f64; 3]; 4] = [
            [60.0, 64.0, 67.0],
            [60.0, 65.0, 69.0],
            [59.0, 62.0, 67.0],
            [60.0, 64.0, 67.0],
        ];
        let length = (2.5 * rate) as usize;
        let mut out = Vec::with_capacity(4 * length);
        for notes in chords {
            let hz = notes.map(|n| 440.0 * 2.0f64.powf((n - 69.0 + cents / 100.0) / 12.0) * speed);
            for i in 0..length {
                let s: f64 = hz
                    .iter()
                    .map(|&f| 0.2 * (TAU * f * i as f64 / rate).sin())
                    .sum();
                out.push(s as f32);
            }
        }
        out
    }

    #[test]
    fn reads_a_detuned_cadences_key_and_tuning() {
        for rate in [44_100.0, RATE, 96_000.0, 192_000.0] {
            let meter = ToneMeter::new(rate).unwrap();
            assert_eq!(meter.length, FFT_LEN, "{rate} Hz capped at 16,384 FFT");
            let tone = measured(&cadence(30.0, 1.0, rate), rate).unwrap();
            let key = tone.key().unwrap();
            assert!(
                key.tonic == 0 && !key.minor && key.confident,
                "{rate} Hz: {key:?}"
            );
            assert!(
                (tone.cents - 30.0).abs() < 3.0,
                "{rate} Hz: {} cents",
                tone.cents
            );
        }
    }

    #[test]
    fn reads_a_semitone_up_when_sped_up_by_one() {
        let tone = measured(&cadence(30.0, 2.0f64.powf(1.0 / 12.0), RATE), RATE).unwrap();
        let key = tone.key().unwrap();
        assert!(key.tonic == 1 && !key.minor && key.confident, "{key:?}");
        assert!((tone.cents - 30.0).abs() < 3.0, "{} cents", tone.cents);
    }

    #[test]
    fn hears_no_key_in_noise() {
        for seed in 1u32..=4 {
            let mut rng = super::super::automix::tests::white(seed);
            let samples: Vec<f32> = (0..12 * RATE as usize).map(|_| rng()).collect();
            let tone = measured(&samples, RATE);
            assert_eq!(tone.and_then(|t| t.key()).map(|k| k.confident), Some(false));
        }
    }

    #[test]
    fn hears_nothing_in_silence() {
        assert_eq!(measured(&vec![0.0; 96_000], RATE), None);
    }

    #[test]
    fn leaves_hum_under_the_sound_end_out() {
        let mut samples = cadence(0.0, 1.0, RATE);
        samples.extend(
            (0..20 * RATE as usize)
                .map(|i| (0.0007 * (TAU * 311.13 * i as f64 / RATE).sin()) as f32),
        );
        let key = measured(&samples, RATE).unwrap().key().unwrap();
        assert!(key.tonic == 0 && !key.minor && key.confident, "{key:?}");
    }

    #[test]
    fn stays_sure_of_a_key_whose_runner_up_is_its_relative() {
        let blend = |other: Tone| Tone {
            chroma: std::array::from_fn(|i| {
                key_tone(0, false, 0.0).chroma[i] + 0.95 * other.chroma[i]
            }),
            cents: 0.0,
        };
        assert!(blend(key_tone(9, true, 0.0)).key().unwrap().confident);
        assert!(!blend(key_tone(7, false, 0.0)).key().unwrap().confident);
    }

    #[test]
    fn agrees_where_the_wheel_says_so_in_tune() {
        let c = key_tone(0, false, 0.0);
        assert_eq!(pair_harmony(Some(&c), Some(&c)), Harmony::Agree);
        assert_eq!(
            pair_harmony(Some(&c), Some(&key_tone(7, false, 0.0))),
            Harmony::Agree
        );
        assert_eq!(
            pair_harmony(Some(&c), Some(&key_tone(9, true, 0.0))),
            Harmony::Agree
        );
        assert_eq!(
            pair_harmony(Some(&c), Some(&key_tone(1, false, 0.0))),
            Harmony::Apart
        );
        assert_eq!(
            pair_harmony(
                Some(&key_tone(0, false, 45.0)),
                Some(&key_tone(1, false, -45.0))
            ),
            Harmony::Agree
        );
    }

    #[test]
    fn detunes_past_35_cents_off_a_semitone_whatever_the_keys() {
        let c = key_tone(0, false, 0.0);
        assert_eq!(
            pair_harmony(Some(&c), Some(&key_tone(0, false, 34.0))),
            Harmony::Agree
        );
        assert_eq!(
            pair_harmony(Some(&c), Some(&key_tone(0, false, 36.0))),
            Harmony::Detuned
        );
        assert_eq!(
            pair_harmony(Some(&c), Some(&key_tone(1, false, 40.0))),
            Harmony::Detuned
        );
    }

    #[test]
    fn leaves_harmony_unknown_without_two_confident_keys() {
        let c = key_tone(0, false, 0.0);
        assert_eq!(pair_harmony(None, Some(&c)), Harmony::Unknown);
        assert_eq!(pair_harmony(Some(&c), None), Harmony::Unknown);
        assert_eq!(pair_harmony(Some(&flat_tone()), Some(&c)), Harmony::Unknown);
    }

    #[test]
    fn rejects_malformed_tone_on_deserialise() {
        assert!(serde_json::from_str::<Tone>(r#"{"chroma":[1,2],"cents":0}"#).is_err());
        assert!(
            serde_json::from_str::<Tone>(r#"{"chroma":[-0.1,0,0,0,0,0,0,0,0,0,0,0],"cents":0}"#)
                .is_err(),
            "negative chroma rejected"
        );
        assert!(
            serde_json::from_str::<Tone>(r#"{"chroma":[1,0,0,0,0,0,0,0,0,0,0,0],"cents":100.5}"#)
                .is_err(),
            "out-of-range cents rejected"
        );
        assert!(
            serde_json::from_str::<Tone>(
                &serde_json::to_string(&key_tone(0, false, 12.0)).unwrap()
            )
            .is_ok()
        );
    }

    #[test]
    fn stays_confident_through_a_quiet_fade_out_and_noise_tail() {
        // 15 s of quiet out-of-key wash and hiss 30 dB below the cadence, still above the silence gate.
        let wash =
            [61.0f64, 63.0, 66.0, 68.0, 70.0].map(|n| 440.0 * 2.0f64.powf((n - 69.0) / 12.0));
        let mut draw = super::super::automix::tests::white(1);
        let mut samples = cadence(0.0, 1.0, RATE);
        samples.extend((0..15 * RATE as usize).map(|n| {
            let notes: f64 = wash
                .iter()
                .map(|&hz| 0.006 * (TAU * hz * n as f64 / RATE).sin())
                .sum();
            notes as f32 + 0.02 * draw()
        }));
        let key = measured(&samples, RATE).unwrap().key().unwrap();
        assert!(key.tonic == 0 && !key.minor && key.confident, "{key:?}");
    }

    #[test]
    fn reads_a_pure_diatonic_scale_confidently() {
        let scale = Tone {
            chroma: [1.0, 0.0, 1.0, 0.0, 1.0, 1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0],
            cents: 0.0,
        };
        let key = scale.key().unwrap();
        assert!(key.tonic == 0 && !key.minor && key.confident, "{key:?}");
    }

    #[test]
    fn treats_diagonal_camelot_keys_as_apart() {
        let c = key_tone(0, false, 0.0);
        assert_eq!(
            pair_harmony(Some(&c), Some(&key_tone(2, true, 0.0))),
            Harmony::Apart
        );
        assert_eq!(
            pair_harmony(Some(&c), Some(&key_tone(4, true, 0.0))),
            Harmony::Apart
        );
        assert_eq!(
            pair_harmony(Some(&c), Some(&key_tone(9, true, 0.0))),
            Harmony::Agree
        );
        assert_eq!(
            pair_harmony(Some(&c), Some(&key_tone(7, false, 0.0))),
            Harmony::Agree
        );
        assert_eq!(
            pair_harmony(Some(&c), Some(&key_tone(5, false, 0.0))),
            Harmony::Agree
        );
    }

    #[test]
    fn ignores_non_finite_samples() {
        let mut samples = cadence(0.0, 1.0, RATE);
        let mid = samples.len() / 2;
        samples[mid] = f32::INFINITY;
        let key = measured(&samples, RATE).unwrap().key().unwrap();
        assert!(key.tonic == 0 && !key.minor && key.confident, "{key:?}");
        assert_eq!(measured(&vec![f32::INFINITY; 48_000], RATE), None);
    }

    #[test]
    fn stays_safe_on_extreme_finite_samples() {
        // Huge finite peaks below f32 square overflow normalise cleanly without NaN.
        let huge: Vec<f32> = cadence(0.0, 1.0, RATE)
            .into_iter()
            .map(|s| s * 1e17)
            .collect();
        let tone = measured(&huge, RATE).unwrap();
        assert!(tone.cents.is_finite() && tone.chroma.iter().all(|v| v.is_finite()));
        let key = tone.key().unwrap();
        assert!(key.tonic == 0 && !key.minor && key.confident, "{key:?}");

        // Samples that overflow f32 inside the FFT magnitude are ignored rather than yielding NaN.
        let overflow: Vec<f32> = cadence(0.0, 1.0, RATE)
            .into_iter()
            .map(|s| s * 1e35)
            .collect();
        assert_eq!(measured(&overflow, RATE), None);
    }
}
