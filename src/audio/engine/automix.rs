//! Automix v2: plans blends on one beat clock with dual-deck time-stretching,
//! harmonic key awareness, beat-model seeding, vocal avoidance, and styled mixing.

use std::{
    collections::HashSet,
    f32::consts::{FRAC_PI_2, TAU},
    f64::consts::SQRT_2,
    ops::RangeInclusive,
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use super::{
    beat_mel::BeatMel,
    stretch::{self, Stretch},
    tone::{Harmony, Key, Tone, harmony},
};
use crate::audio::{FadeCurve, Sung};

/// Outgoing end held back and analysed, matching the beat model's 30 s window.
pub(in crate::audio) const TAIL_SECS: f64 = 30.0;
/// Incoming start decoded ahead for build, voice, key, and beat analysis.
pub(super) const INTRO_SECS: f64 = 30.0;
/// Longest song span either deck covers in a synced blend.
pub(super) const SPAN_SECS: f64 = BeatMel::SECONDS;
/// Extra pre-queue reach when a beat model is active so predictions finish in time.
pub(in crate::audio) const BEAT_MODEL_SECS: f64 = 10.0;
/// Unsynced blend bounds, in seconds.
const MIN_SECS: f64 = 3.0;
const MAX_SECS: f64 = 12.0;
/// Tracks shorter than these blend over at most half themselves without a beat.
const SHORT_TAIL_SECS: f64 = 20.0;
const SHORT_INTRO_SECS: f64 = MAX_SECS;
/// Analysis steps a second (2.5 ms) so beat grids align within a few ms.
const HOPS_PER_SEC: u32 = 400;
const SMOOTH_HOPS: usize = HOPS_PER_SEC as usize / 2;
const RECENT_HOPS: usize = HOPS_PER_SEC as usize / 100;
const BEFORE_HOPS: usize = HOPS_PER_SEC as usize * 8 / 100;
const MIN_RISE: f32 = 0.3;
const MAX_RISE: f32 = 1.0;
/// Linear power ratio gates matching `MIN_RISE` and `MAX_RISE` so flat hops skip `log10`.
const MIN_RISE_RATIO: f64 = 1.995_262_314_968_879_5;
const MAX_RISE_RATIO: f64 = 10.0;
const QUIET_DB: f32 = 6.0;
const FADE_DB_PER_SEC: f32 = 1.0;
const HELD_SECS: usize = 5;
const SWELL_DB: f32 = 3.0;
const HISS_DB: f32 = 30.0;
const FADED_DB: f32 = 20.0;
const MIN_BPM: f64 = 70.0;
const MAX_BPM: f64 = 180.0;
const LIKELY_BPM: f64 = 120.0;
const MIN_PULSE: f64 = 0.25;
const SPREAD_HOPS: usize = 4;
const SEARCH_HOPS: i32 = 3;
const ANCHOR_HOPS: i32 = 8;
const STRETCH_SECS: f64 = 4.0;
const CENTRE_HOPS: f64 = 6.0;
/// Max shift snapping a beat model's grid onto audio attacks (40 ms).
const PHASE_HOPS: i32 = HOPS_PER_SEC as i32 / 25;
const PHASE_CONTRAST: f32 = 2.0;
const STEADY_HOPS: f64 = 4.0;
const MIN_CLARITY: f64 = 5.5;
const KEPT_SHARE: f64 = 2.0 / 3.0;
const THIRDS: f64 = 0.2;
const HALF: f64 = 0.8;
const MIN_BEATS: usize = 6;
const MAX_DRIFT: f64 = 0.1;
const BAR_CLARITY: f64 = 1.5;
/// Widest folded tempo gap met on one clock (within Stretch's 30% limit).
const MAX_GAP: f64 = 0.25;
/// Synced phrase lengths tried, longest first.
const PHRASES: [usize; 3] = [16, 8, 4];
const LEAD_BARS: usize = 4;
const SETTLE_BARS: usize = 2;
/// Ramp steepness in BPM per bar: gentle first, steeper before falling back.
const SLOPE: f64 = 2.5;
const STEEP_SLOPE: f64 = 5.0;
/// Bar cap when vocal positions are unknown or keys are apart.
const UNSUNG_BARS: usize = 4;
const BAR_BEATS: f64 = 4.0;
const BASS_SHARE: f64 = 0.15;
const HARD_DB: f32 = 6.0;
const ECHO_BEATS: f64 = 4.0;
const FEEDBACK: f32 = 0.45;
/// Crossfade length for the echo seam, in seconds.
const EDGE_SECS: f32 = 0.01;
const ECHO_LOW_HZ: f32 = 4_000.0;
const ECHO_HIGH_HZ: f32 = 150.0;
const SWEEP_TO_HZ: f64 = 300.0;
const OPEN_HZ: f64 = 20_000.0;
const SWEEP_FROM_HZ: f64 = 1_200.0;
const OPENED_HZ: f64 = 15.0;
const OPEN_BY: f32 = 0.6;
const DRY_TAIL: f32 = 0.1;
const RETUNE_FRAMES: usize = 32;
const SKEW: f32 = 0.6;
/// Most the low-shelf lifts a deck's bass to undo its fade (+12 dB), capping near silence.
const MAX_BASS_LIFT: f32 = 4.0;
const SUNG_SLACK_SECS: f64 = 1.5;
const BASS_HZ: f32 = 160.0;
const HIGH_HZ: f32 = 2_000.0;
const TRADE_SECS: f64 = 0.5;
const FLOOR: f32 = 1e-10;
const DENORMAL: f32 = 1e-20;
/// Damping factor `1 / Q` for a 2nd-order Butterworth stage, cascaded for 24 dB/oct with no ringing.
const BUTTERWORTH_K: f64 = SQRT_2;

// Beat-model seed grid parameters (matching Beat This! peak picking).
const PEAK_FRAMES: usize = 3;
const GAP_SPREAD: f64 = 0.1;
const STEADY_GAPS: f64 = 0.75;
const SINGLE_GAPS: f64 = 0.6;
const MAX_STRAY: f64 = 0.1;
const MAX_OFFSET: f64 = 0.08;
const MIN_COVER: f64 = 0.4;
const BAR_SHARE: f64 = 0.6;
const BAR_LEAD: usize = 2;
const MIN_DOWNBEATS: usize = 5;

/// Finds beats and downbeats from a 30 s mel spectrogram (`1500 * 128` floats).
pub trait BeatTracking: Send + Sync {
    fn seed(&self, mel: &[f32], cancel: &AtomicBool) -> Result<Option<Seed>, String>;
    fn unload(&self) {}
    fn retire_and_unload(&self) {
        self.unload();
    }
    fn unload_if_idle(&self, _: Instant, _: Duration) -> Option<Duration> {
        None
    }
}

/// Parabolic peak vertex through three evenly spaced samples, clamped to `[-0.5, 0.5]`.
pub(super) fn vertex(before: f64, at: f64, after: f64) -> f64 {
    let curve = before - 2.0 * at + after;
    if curve < 0.0 && curve.is_finite() {
        ((before - after) / (2.0 * curve)).clamp(-0.5, 0.5)
    } else {
        0.0
    }
}

/// Two cascaded one-pole low-passes over two lanes for stereo echo damping and meter bands.
#[derive(Clone, Copy)]
struct Lows {
    coeff: [f32; 2],
    a: [f32; 2],
    b: [f32; 2],
}

impl Lows {
    fn pole(hz: f32, rate: u32) -> f32 {
        1.0 - (-TAU * hz / rate as f32).exp()
    }

    fn new(hz: f32, rate: u32) -> Self {
        let p = Self::pole(hz, rate);
        Self {
            coeff: [p, p],
            a: [0.0; 2],
            b: [0.0; 2],
        }
    }

    fn pair(hz0: f32, hz1: f32, rate: u32) -> Self {
        Self {
            coeff: [Self::pole(hz0, rate), Self::pole(hz1, rate)],
            a: [0.0; 2],
            b: [0.0; 2],
        }
    }

    #[inline(always)]
    fn step(&mut self, x: [f32; 2]) -> [f32; 2] {
        self.a[0] += self.coeff[0] * (x[0] - self.a[0]);
        self.a[1] += self.coeff[1] * (x[1] - self.a[1]);
        self.b[0] += self.coeff[0] * (self.a[0] - self.b[0]);
        self.b[1] += self.coeff[1] * (self.a[1] - self.b[1]);
        self.b
    }

    #[inline(always)]
    fn flush(&mut self) {
        for c in 0..2 {
            if self.a[c].abs() < DENORMAL && self.b[c].abs() < DENORMAL {
                self.a[c] = 0.0;
                self.b[c] = 0.0;
            }
        }
    }

    #[inline(always)]
    fn run(&mut self, x: [f32; 2]) -> [f32; 2] {
        let out = self.step(x);
        self.flush();
        out
    }
}

/// Stereo TPT state-variable stage in f64, unconditionally stable through fast cutoff sweeps.
#[derive(Clone, Copy)]
struct Stage {
    a1: f64,
    a2: f64,
    a3: f64,
}

impl Stage {
    fn new(hz: f64, rate: f64) -> Self {
        let g = (std::f64::consts::PI * hz.min(0.49 * rate) / rate).tan();
        let a1 = 1.0 / (1.0 + g * (g + BUTTERWORTH_K));
        let a2 = g * a1;
        let a3 = g * a2;
        Self { a1, a2, a3 }
    }

    #[inline(always)]
    fn advance(self, x: [f64; 2], z0: &mut [f64; 2], z1: &mut [f64; 2]) -> ([f64; 2], [f64; 2]) {
        let limit = f64::from(DENORMAL);
        let mut v1 = [0.0; 2];
        let mut v2 = [0.0; 2];
        for c in 0..2 {
            let v3 = x[c] - z1[c];
            v1[c] = self.a1 * z0[c] + self.a2 * v3;
            v2[c] = z1[c] + self.a2 * z0[c] + self.a3 * v3;
            z0[c] = 2.0 * v1[c] - z0[c];
            z1[c] = 2.0 * v2[c] - z1[c];
            if z0[c].abs() < limit && z1[c].abs() < limit {
                z0[c] = 0.0;
                z1[c] = 0.0;
            }
        }
        (v1, v2)
    }

    #[inline(always)]
    fn step_low(self, x: [f64; 2], z0: &mut [f64; 2], z1: &mut [f64; 2]) -> [f64; 2] {
        self.advance(x, z0, z1).1
    }

    #[inline(always)]
    fn step_high(self, x: [f64; 2], z0: &mut [f64; 2], z1: &mut [f64; 2]) -> [f64; 2] {
        let (v1, v2) = self.advance(x, z0, z1);
        [
            x[0] - BUTTERWORTH_K * v1[0] - v2[0],
            x[1] - BUTTERWORTH_K * v1[1] - v2[1],
        ]
    }

    /// Exact Butterworth low-shelf stage: `y == x` at `gain == 1`, 12 dB/oct HPF at `gain == 0`.
    #[inline(always)]
    fn step_shelf(
        self,
        x: [f64; 2],
        gain: f64,
        band_gain: f64,
        z0: &mut [f64; 2],
        z1: &mut [f64; 2],
    ) -> [f64; 2] {
        let (v1, v2) = self.advance(x, z0, z1);
        let k_band = band_gain - BUTTERWORTH_K;
        let k_low = gain - 1.0;
        [
            x[0] + k_band * v1[0] + k_low * v2[0],
            x[1] + k_band * v1[1] + k_low * v2[1],
        ]
    }
}

/// Stereo 2nd-order Butterworth high-pass (12 dB/oct), keeping 90 deg at corner so dry tails never notch.
#[derive(Clone, Copy)]
struct SweepHigh {
    stage: Stage,
    z0: [f64; 2],
    z1: [f64; 2],
}

impl SweepHigh {
    fn new(hz: f64, rate: f64) -> Self {
        Self {
            stage: Stage::new(hz, rate),
            z0: [0.0; 2],
            z1: [0.0; 2],
        }
    }

    fn tune(&mut self, hz: f64, rate: f64) {
        self.stage = Stage::new(hz, rate);
    }

    #[inline(always)]
    fn run(&mut self, x: [f32; 2]) -> [f32; 2] {
        let out = self.stage.step_high(
            [f64::from(x[0]), f64::from(x[1])],
            &mut self.z0,
            &mut self.z1,
        );
        [out[0] as f32, out[1] as f32]
    }
}

/// Stereo 4th-order Linkwitz-Riley TPT-SVF (24 dB/oct) with flat Butterworth low-shelf bass trading.
#[derive(Clone, Copy)]
struct Filter4 {
    stage: Stage,
    z0a: [f64; 2],
    z1a: [f64; 2],
    z0b: [f64; 2],
    z1b: [f64; 2],
}

impl Filter4 {
    fn new(hz: f64, rate: f64) -> Self {
        Self {
            stage: Stage::new(hz, rate),
            z0a: [0.0; 2],
            z1a: [0.0; 2],
            z0b: [0.0; 2],
            z1b: [0.0; 2],
        }
    }

    fn tune(&mut self, hz: f64, rate: f64) {
        self.stage = Stage::new(hz, rate);
    }

    #[inline(always)]
    fn low(&mut self, x: [f32; 2]) -> [f32; 2] {
        let s1 = self.stage.step_low(
            [f64::from(x[0]), f64::from(x[1])],
            &mut self.z0a,
            &mut self.z1a,
        );
        let s2 = self.stage.step_low(s1, &mut self.z0b, &mut self.z1b);
        [s2[0] as f32, s2[1] as f32]
    }

    #[inline(always)]
    fn shelf_gains(bass: f64) -> (f64, f64) {
        if bass <= 0.0 {
            return (0.0, 0.0);
        }
        let gain = bass.sqrt();
        (gain, gain.sqrt() * BUTTERWORTH_K)
    }

    #[inline(always)]
    fn shelf_with(&mut self, x: [f32; 2], gain: f64, band_gain: f64) -> [f32; 2] {
        let s1 = self.stage.step_shelf(
            [f64::from(x[0]), f64::from(x[1])],
            gain,
            band_gain,
            &mut self.z0a,
            &mut self.z1a,
        );
        let s2 = self
            .stage
            .step_shelf(s1, gain, band_gain, &mut self.z0b, &mut self.z1b);
        [s2[0] as f32, s2[1] as f32]
    }

    /// Cascaded Butterworth low-shelf yielding exact `|H| = (w^4 + bass * w0^4) / (w^4 + w0^4)`.
    #[inline(always)]
    fn shelf(&mut self, x: [f32; 2], bass: f64) -> [f32; 2] {
        let (gain, band_gain) = Self::shelf_gains(bass);
        self.shelf_with(x, gain, band_gain)
    }
}

#[derive(Deserialize)]
struct RawBeats {
    period: f64,
    first: f64,
    downbeat: Option<f64>,
}

/// Steady beat in frames: period, first beat, and first downbeat of a 4-beat bar if clear.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawBeats")]
pub struct Beats {
    pub period: f64,
    pub first: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub downbeat: Option<f64>,
}

impl TryFrom<RawBeats> for Beats {
    type Error = &'static str;

    fn try_from(raw: RawBeats) -> Result<Self, Self::Error> {
        let bound = Analysis::MAX_FRAMES as f64;
        if !(raw.period > 0.0
            && raw.period <= bound
            && raw.first >= 0.0
            && raw.first <= bound
            && raw
                .downbeat
                .is_none_or(|d| d.is_finite() && d >= 0.0 && d <= bound))
        {
            return Err("invalid beats grid");
        }
        Ok(Self {
            period: raw.period,
            first: raw.first,
            downbeat: raw.downbeat,
        })
    }
}

impl Beats {
    /// Normalises any `beat` back to the first at or past 0, and `downbeat` to its first bar.
    pub(super) fn from_beat(period: f64, beat: f64, downbeat: Option<f64>) -> Self {
        let (_, first) = first_beat((period, beat));
        let bar = downbeat.map(|d| ((d - first) / period).round() as i64);
        Self {
            period,
            first,
            downbeat: bar.map(|b| first + b.rem_euclid(4) as f64 * period),
        }
    }
}

/// Frames from a window's start to where singing first begins and last ends.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Voice {
    Unsung,
    Sung { first: f64, last: f64 },
}

#[derive(Deserialize)]
struct RawAnalysis {
    frames: usize,
    #[serde(default)]
    beats: Option<Beats>,
    bass: bool,
    #[serde(default)]
    voice: Option<Voice>,
    #[serde(default)]
    tone: Option<Tone>,
    outro: f64,
    build: f64,
    #[serde(alias = "endsLoud")]
    ends_loud: bool,
}

/// Compact per-window analysis cached on disk and used to plan Automix blends.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawAnalysis")]
pub struct Analysis {
    pub frames: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub beats: Option<Beats>,
    pub bass: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice: Option<Voice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tone: Option<Tone>,
    outro: f64,
    build: f64,
    ends_loud: bool,
}

impl TryFrom<RawAnalysis> for Analysis {
    type Error = &'static str;

    fn try_from(raw: RawAnalysis) -> Result<Self, Self::Error> {
        let valid_voice = match raw.voice {
            None | Some(Voice::Unsung) => true,
            Some(Voice::Sung { first, last }) => {
                first.is_finite() && last.is_finite() && first >= 0.0 && last >= first
            }
        };
        if raw.frames > Self::MAX_FRAMES
            || !raw.outro.is_finite()
            || raw.outro < 0.0
            || !raw.build.is_finite()
            || raw.build < 0.0
            || !valid_voice
        {
            return Err("invalid analysis");
        }
        Ok(Self {
            frames: raw.frames,
            beats: raw.beats,
            bass: raw.bass,
            voice: raw.voice,
            tone: raw.tone,
            outro: raw.outro,
            build: raw.build,
            ends_loud: raw.ends_loud,
        })
    }
}

impl Analysis {
    /// Upper bound on persisted frame counts so cross-rate scaling never overflows.
    pub const MAX_FRAMES: usize = 100_000_000;

    /// Scales frame counts and positions by `ratio` for matching another sample rate.
    pub fn scaled(&self, ratio: f64) -> Self {
        if !ratio.is_finite() || ratio <= 0.0 {
            return self.clone();
        }
        let scaled_frames = (self.frames as f64 * ratio)
            .round()
            .clamp(0.0, Self::MAX_FRAMES as f64) as usize;
        let limit = scaled_frames as f64;
        let beats = self.beats.and_then(|b| {
            let period = b.period * ratio;
            let first = b.first * ratio;
            let downbeat = b.downbeat.map(|d| d * ratio);
            if !period.is_finite()
                || period <= 0.0
                || !first.is_finite()
                || !downbeat.is_none_or(f64::is_finite)
            {
                return None;
            }
            Some(Beats {
                period,
                first,
                downbeat,
            })
        });
        let voice = self.voice.map(|v| match v {
            Voice::Unsung => Voice::Unsung,
            Voice::Sung { first, last } => Voice::Sung {
                first: (first * ratio).clamp(0.0, limit),
                last: (last * ratio).clamp(0.0, limit),
            },
        });
        Self {
            frames: scaled_frames,
            beats,
            bass: self.bass,
            voice,
            tone: self.tone.clone(),
            outro: (self.outro * ratio).clamp(0.0, limit),
            build: (self.build * ratio).clamp(0.0, limit),
            ends_loud: self.ends_loud,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn from_power(
        frames: usize,
        hop: usize,
        second_hops: usize,
        power: &[f32],
        beats: Option<Beats>,
        bass: bool,
        voice: Option<Voice>,
        tone: Option<Tone>,
    ) -> Self {
        let loud = if power.is_empty() {
            0.0
        } else {
            10.0 * loud(power).log10()
        };
        let intro_hops = (SHORT_INTRO_SECS * second_hops as f64) as usize;
        let intro_max = power[..power.len().min(intro_hops)]
            .iter()
            .copied()
            .reduce(f32::max);
        let (quiet, quiet_gate) = match intro_max {
            Some(p) => {
                let db = 10.0 * p.log10() - QUIET_DB;
                // Slightly below the exact linear boundary so log10 only runs at the crossing.
                (db, 10f32.powf((db - 0.001) / 10.0))
            }
            None => (f32::MIN, f32::MIN),
        };
        let outro = fade_out(power, loud, hop, second_hops);
        let build = power
            .iter()
            .position(|&p| p >= quiet_gate && 10.0 * p.log10() >= quiet)
            .map_or(frames as f64, |i| (i * hop) as f64);
        let last = power.len().saturating_sub(second_hops);
        let ends_loud = power[last..]
            .iter()
            .copied()
            .reduce(f32::max)
            .is_some_and(|p| 10.0 * p.log10() >= loud - HARD_DB);
        Self {
            frames,
            beats,
            bass,
            voice,
            tone,
            outro,
            build,
            ends_loud,
        }
    }

    /// Echo-out length (2 to `ECHO_BEATS` beats) and beat period for a hard-ending beat track.
    fn echo(&self, longest: f64) -> Option<(f64, f64)> {
        if self.outro != 0.0 || !self.ends_loud {
            return None;
        }
        let beats = self.beats?;
        let end = self.frames as f64;
        let target = (ECHO_BEATS * beats.period).min(longest);
        let k = ((end - target - beats.first) / beats.period)
            .ceil()
            .max(0.0);
        let len = end - beats.first - k * beats.period;
        // At least the dry first beat and one repeat; shorter cuts off with no echo.
        (len >= 2.0 * beats.period && len <= longest).then_some((len, beats.period))
    }
}

/// Which end of a track an `AutomixAnalyses` entry covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Window {
    Intro,
    Tail,
}

#[derive(Deserialize)]
struct RawTailAnalysis {
    end: u64,
    analysis: Analysis,
}

/// Cached tail analysis paired with the frame index where sound ended.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawTailAnalysis")]
pub struct TailAnalysis {
    pub end: u64,
    pub analysis: Analysis,
}

impl TryFrom<RawTailAnalysis> for TailAnalysis {
    type Error = &'static str;

    fn try_from(raw: RawTailAnalysis) -> Result<Self, Self::Error> {
        if raw.end > 1_000_000_000_000 {
            return Err("invalid tail end");
        }
        Ok(Self {
            end: raw.end,
            analysis: raw.analysis,
        })
    }
}

const MODELLED_INTRO: u8 = 1 << 0;
const MODELLED_TAIL: u8 = 1 << 1;

fn window_bit(window: Window) -> u8 {
    match window {
        Window::Intro => MODELLED_INTRO,
        Window::Tail => MODELLED_TAIL,
    }
}

fn is_zero_u8(v: &u8) -> bool {
    *v == 0
}

fn serialize_modelled<S: serde::Serializer>(mask: &u8, serializer: S) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeSeq;
    let len = usize::from(mask & MODELLED_INTRO != 0) + usize::from(mask & MODELLED_TAIL != 0);
    let mut seq = serializer.serialize_seq(Some(len))?;
    if mask & MODELLED_INTRO != 0 {
        seq.serialize_element(&Window::Intro)?;
    }
    if mask & MODELLED_TAIL != 0 {
        seq.serialize_element(&Window::Tail)?;
    }
    seq.end()
}

fn deserialize_modelled<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<u8, D::Error> {
    struct MaskVisitor;
    impl<'de> serde::de::Visitor<'de> for MaskVisitor {
        type Value = u8;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an optional list of windows")
        }

        fn visit_none<E: serde::de::Error>(self) -> Result<u8, E> {
            Ok(0)
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<u8, E> {
            Ok(0)
        }

        fn visit_some<D2: serde::Deserializer<'de>>(
            self,
            deserializer: D2,
        ) -> Result<u8, D2::Error> {
            deserializer.deserialize_seq(self)
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<u8, A::Error> {
            let mut mask = 0u8;
            while let Some(w) = seq.next_element::<Window>()? {
                mask |= window_bit(w);
            }
            Ok(mask)
        }
    }
    deserializer.deserialize_option(MaskVisitor)
}

/// Automix analyses for one file, kept between plays so replays skip decoding.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AutomixAnalyses {
    version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intro: Option<Analysis>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail: Option<TailAnalysis>,
    // 1-byte bitmask of beat-modelled windows, kept JSON-compatible as `["intro", "tail"]`.
    #[serde(
        default,
        skip_serializing_if = "is_zero_u8",
        serialize_with = "serialize_modelled",
        deserialize_with = "deserialize_modelled"
    )]
    modelled: u8,
}

impl Default for AutomixAnalyses {
    fn default() -> Self {
        Self {
            version: Self::CURRENT,
            intro: None,
            tail: None,
            modelled: 0,
        }
    }
}

impl AutomixAnalyses {
    /// Bumped whenever the analysis format changes so stale entries are rebuilt.
    pub const CURRENT: u32 = 5;

    pub fn mark(&mut self, window: Window, modelled: bool) {
        let bit = window_bit(window);
        if modelled {
            self.modelled |= bit;
        } else {
            self.modelled &= !bit;
        }
    }

    fn is_modelled(&self, window: Window) -> bool {
        self.modelled & window_bit(window) != 0
    }

    /// `None` for older versions; while `modelling`, clears windows not yet beat-modelled.
    pub fn fresh(&self, modelling: bool) -> Option<Self> {
        if self.version != Self::CURRENT {
            return None;
        }
        let mut fresh = self.clone();
        if modelling && !self.is_modelled(Window::Intro) {
            fresh.intro = None;
        }
        if modelling && !self.is_modelled(Window::Tail) {
            fresh.tail = None;
        }
        Some(fresh)
    }

    /// Fills missing or unmodelled windows from `older` so beat-modelled work is never downgraded.
    pub fn merged(&self, older: &Self) -> Self {
        if self.version != Self::CURRENT {
            return if older.version == Self::CURRENT {
                older.clone()
            } else {
                self.clone()
            };
        }
        if older.version != Self::CURRENT {
            return self.clone();
        }
        let mut combined = self.clone();
        let keep_older =
            |combined: &Self, w: Window| older.is_modelled(w) && !combined.is_modelled(w);
        if let Some(intro) = &older.intro
            && (combined.intro.is_none() || keep_older(&combined, Window::Intro))
        {
            combined.intro = Some(intro.clone());
            combined.mark(Window::Intro, older.is_modelled(Window::Intro));
        }
        if let Some(tail) = &older.tail
            && (combined.tail.is_none() || keep_older(&combined, Window::Tail))
        {
            combined.tail = Some(tail.clone());
            combined.mark(Window::Tail, older.is_modelled(Window::Tail));
        }
        combined
    }
}

/// Incremental hop-energy meter so analysis never needs a second copy of decoded PCM.
pub(super) struct Meter {
    rate: u32,
    speed: f64,
    hop: usize,
    inv_hop: f32,
    frames: usize,
    bands: Lows,
    all: Vec<f64>,
    low: Vec<f64>,
    high: Vec<f64>,
    sums: (f32, f32, f32),
    in_hop: usize,
}

impl Meter {
    pub(super) fn new(rate: u32, capacity: usize, speed: f64) -> Self {
        let hop = (rate / HOPS_PER_SEC).max(1) as usize;
        let cap = capacity / hop + 1;
        let mut all = Vec::with_capacity(cap);
        let mut low = Vec::with_capacity(cap);
        let mut high = Vec::with_capacity(cap);
        all.push(0.0);
        low.push(0.0);
        high.push(0.0);
        Self {
            rate,
            speed,
            hop,
            inv_hop: 1.0 / hop as f32,
            frames: 0,
            bands: Lows::pair(BASS_HZ, HIGH_HZ, rate),
            all,
            low,
            high,
            sums: (0.0, 0.0, 0.0),
            in_hop: 0,
        }
    }

    #[cfg(test)]
    pub(super) fn add(&mut self, samples: &[f32], channels: usize) {
        if samples.is_empty() || channels == 0 {
            return;
        }
        let frames = samples.len() / channels;
        if channels == 1 {
            self.add_mono(&samples[..frames]);
        } else {
            let mut mono = vec![0.0; frames];
            super::downmix_mono(samples, channels, &mut mono);
            self.add_mono(&mono);
        }
    }

    /// Feeds pre-mixed mono samples so callers only downmix each decoded chunk once.
    pub(super) fn add_mono(&mut self, mono: &[f32]) {
        if mono.is_empty() {
            return;
        }
        let (mut bands, mut sums, mut in_hop) = (self.bands, self.sums, self.in_hop);
        let (hop, inv_hop) = (self.hop, self.inv_hop);
        let mut rest = mono;
        while !rest.is_empty() {
            let run = rest.len().min(hop - in_hop);
            let (chunk, tail) = rest.split_at(run);
            rest = tail;
            for &x in chunk {
                let filtered = bands.step([x, x]);
                let highs = x - filtered[1];
                sums.0 += x * x;
                sums.1 += filtered[0] * filtered[0];
                sums.2 += highs * highs;
            }
            in_hop += run;
            if in_hop == hop {
                bands.flush();
                let last_a = *self.all.last().unwrap();
                let last_l = *self.low.last().unwrap();
                let last_h = *self.high.last().unwrap();
                self.all.push(last_a + f64::from(sums.0 * inv_hop));
                self.low.push(last_l + f64::from(sums.1 * inv_hop));
                self.high.push(last_h + f64::from(sums.2 * inv_hop));
                sums = (0.0, 0.0, 0.0);
                in_hop = 0;
            }
        }
        self.bands = bands;
        self.sums = sums;
        self.in_hop = in_hop;
        self.frames += mono.len();
    }

    /// Finishes analysis over `frames`, snapping `seed` onto attacks or detecting onsets alone.
    pub(super) fn analysis(
        &self,
        frames: usize,
        seed: Option<Beats>,
        voice: Option<Voice>,
        tone: Option<Tone>,
    ) -> Analysis {
        let frames = frames.min(self.frames);
        let hops = frames / self.hop;
        let second_hops = ((f64::from(HOPS_PER_SEC)) / self.speed).round().max(1.0) as usize;
        let power = smooth_power(&self.all, hops);
        Analysis::from_power(
            frames,
            self.hop,
            second_hops,
            &power,
            self.beats(hops, seed),
            self.low[hops] > BASS_SHARE * self.all[hops],
            voice,
            tone,
        )
    }

    fn beats(&self, hops: usize, seed: Option<Beats>) -> Option<Beats> {
        let (onsets, hits) =
            onsets_and_hits(&self.all, &self.low, &self.high, hops, seed.is_none());
        let h = self.hop as f64;
        if let Some(seed) = seed {
            let moved = phased(&onsets, (seed.period / h, seed.first / h))
                .map_or(0.0, |g| g.1 * h - seed.first);
            return Some(Beats::from_beat(
                seed.period,
                seed.first + moved,
                seed.downbeat.map(|d| d + moved),
            ));
        }
        beats(&onsets, &hits, f64::from(self.rate) / h, self.speed).map(|b| Beats {
            period: b.0 * h,
            first: b.1 * h,
            downbeat: downbeat(&hits, b).map(|d| d * h),
        })
    }
}

/// Convenience one-shot analysis of `samples` stretched to `speed` (including tone).
#[cfg(test)]
pub(super) fn analyse(samples: &[f32], rate: u32, channels: usize, speed: f64) -> Analysis {
    let frames = samples.len() / channels.max(1);
    let mut meter = Meter::new(rate, frames, speed);
    meter.add(samples, channels);
    let tone = super::tone::ToneMeter::new(f64::from(rate)).and_then(|mut tm| {
        tm.add(samples, channels);
        tm.tone()
    });
    meter.analysis(frames, None, None, tone)
}

/// Beat model output in seconds from its window start, pruned to its steady grid if one exists.
#[derive(Debug, Clone, PartialEq)]
pub struct Seed {
    pub times: Vec<f64>,
    pub downbeats: Vec<f64>,
    pub gap: Option<f64>,
}

impl Seed {
    /// Fits the beats inside `0..within` (window starting `from` frames into the meter).
    pub fn beats(&self, rate: f64, from: f64, within: usize) -> Option<Beats> {
        if within == 0 {
            return None;
        }
        let filtered: Vec<f64> = self
            .times
            .iter()
            .copied()
            .filter(|&t| {
                let f = from + t * rate;
                f >= 0.0 && f < within as f64
            })
            .collect();
        let g = grid_from_times(&filtered, &self.downbeats, self.gap, false)?;
        if g.offset > MAX_OFFSET {
            return None;
        }
        let (&first, &last) = (g.times.first()?, g.times.last()?);
        if (last - first + g.period) * rate < MIN_COVER * within as f64 {
            return None;
        }
        Some(Beats::from_beat(
            g.period * rate,
            from + g.beat * rate,
            g.downbeat.map(|d| from + d * rate),
        ))
    }
}

struct SeedGrid {
    period: f64,
    beat: f64,
    downbeat: Option<f64>,
    times: Vec<f64>,
    gap: f64,
    drift: f64,
    offset: f64,
}

/// Picks beats and downbeats from model logits, rejecting too few beats or a drifting tempo.
pub fn seed(beats: &[f32], downbeats: &[f32]) -> Option<Seed> {
    let found: Vec<f64> = peaks(beats)
        .into_iter()
        .map(|p| p / BeatMel::FRAMES_PER_SEC)
        .collect();
    let downs: Vec<f64> = peaks(downbeats)
        .into_iter()
        .map(|p| p / BeatMel::FRAMES_PER_SEC)
        .collect();
    let whole = grid_from_times(&found, &downs, None, false);
    if found.len() < MIN_BEATS || whole.as_ref().is_some_and(|w| w.drift > MAX_STRAY) {
        return None;
    }
    Some(Seed {
        times: whole.as_ref().map_or(found, |w| w.times.clone()),
        downbeats: downs,
        gap: whole.map(|w| w.gap),
    })
}

/// Fits a steady grid in seconds through `found` beat timestamps and optional `downbeats`.
fn grid_from_times(
    found: &[f64],
    downbeats: &[f64],
    gap: Option<f64>,
    halved_from_fast: bool,
) -> Option<SeedGrid> {
    if found.len() < MIN_BEATS {
        return None;
    }
    let gaps: Vec<f64> = found.windows(2).map(|w| w[1] - w[0]).collect();
    let mut median = match gap {
        Some(g) => g,
        None => {
            let mut sorted = gaps.clone();
            sorted.sort_by(f64::total_cmp);
            sorted[sorted.len() / 2]
        }
    };
    let span_of = |g: f64, med: f64| -> Option<f64> {
        let step = (g / med).round();
        (step > 0.0 && (g - step * med).abs() <= GAP_SPREAD * med).then_some(step)
    };
    if gap.is_none() {
        let mut single: Vec<f64> = gaps
            .iter()
            .copied()
            .filter(|&g| span_of(g, median) == Some(1.0))
            .collect();
        if single.is_empty() {
            return None;
        }
        single.sort_by(f64::total_cmp);
        median = single[single.len() / 2];
    }
    let spans: Vec<Option<f64>> = gaps.iter().map(|&g| span_of(g, median)).collect();
    let steady = spans.iter().filter(|s| s.is_some()).count();
    if (steady as f64) < STEADY_GAPS * gaps.len() as f64 {
        return None;
    }

    let spanned = |i: isize| i >= 0 && (i as usize) < spans.len() && spans[i as usize].is_some();
    let (mut times, mut numbers): (Vec<f64>, Vec<f64>) = (Vec::new(), Vec::new());
    for (idx, &time) in found.iter().enumerate() {
        let i = idx as isize;
        if !(spanned(i - 1) && (spanned(i - 2) || spanned(i)) || spanned(i) && spanned(i + 1)) {
            continue;
        }
        let step = times
            .last()
            .map_or(0.0, |&prev| ((time - prev) / median).round());
        if !times.is_empty() && step <= 0.0 {
            continue;
        }
        times.push(time);
        numbers.push(numbers.last().copied().unwrap_or(0.0) + step);
    }
    if times.len() < MIN_BEATS {
        return None;
    }
    let (mut period, beat) = fit(times.len(), |i| (numbers[i], times[i], 1.0))?;

    // Off-beats heard often or tempo past max BPM: halve by keeping the downbeat parity.
    let single_count = spans.iter().filter(|&&s| s == Some(1.0)).count();
    let fast = period < 60.0 / MAX_BPM;
    if (single_count as f64) < SINGLE_GAPS * steady as f64 || fast {
        let mut parity = [0usize; 2];
        let lo = times[0] - period / 2.0;
        let hi = times[times.len() - 1] + period / 2.0;
        for &d in downbeats {
            if (lo..=hi).contains(&d) {
                let p = (((d - beat) / period).round() as i64).rem_euclid(2) as usize;
                parity[p] += 1;
            }
        }
        if parity[0] == parity[1] {
            for &num in &numbers {
                parity[(num as i64).rem_euclid(2) as usize] += 1;
            }
        }
        let kept = usize::from(parity[1] > parity[0]);
        let kept_times: Vec<f64> = times
            .iter()
            .zip(&numbers)
            .filter(|&(_, &n)| (n as i64).rem_euclid(2) as usize == kept)
            .map(|(&t, _)| t)
            .collect();
        let mut halved = grid_from_times(&kept_times, downbeats, None, fast)?;
        halved.times = times;
        halved.gap = median;
        return Some(halved);
    }

    let (mut squares, mut offset) = (0.0f64, 0.0f64);
    for (&number, &time) in numbers.iter().zip(&times) {
        let off = beat + number * period - time;
        squares += off * off;
        offset = offset.max(off.abs());
    }
    while period > 60.0 / MIN_BPM {
        period /= 2.0;
    }
    let drift = (squares / times.len() as f64).sqrt() / period;

    // Only downbeats inside this span vote so outside metre changes never sway the bar phase.
    let lo = times[0] - period / 2.0;
    let hi = times[times.len() - 1] + period / 2.0;
    let bars: HashSet<i64> = downbeats
        .iter()
        .copied()
        .filter(|d| (lo..=hi).contains(d))
        .map(|d| ((d - beat) / period).round() as i64)
        .collect();
    let mut on_beat = [0usize; 4];
    for &bar in &bars {
        on_beat[bar.rem_euclid(4) as usize] += 1;
    }
    let enough = |count: usize, next: usize| -> bool {
        let unanimous = count == MIN_DOWNBEATS - 1 && count == bars.len();
        (count >= MIN_DOWNBEATS || unanimous)
            && (count as f64) >= BAR_SHARE * bars.len() as f64
            && count >= BAR_LEAD * next
    };
    let mut phase = 0usize;
    for i in 1..4 {
        if on_beat[i] > on_beat[phase] {
            phase = i;
        }
    }
    let mut sorted = on_beat;
    sorted.sort_unstable();
    let downbeat = if enough(on_beat[phase], sorted[2]) {
        Some(beat + phase as f64 * period)
    } else if halved_from_fast {
        // Fast 4/4 halved into half time puts downbeats every two beats, splitting a parity pair.
        let even = on_beat[0] + on_beat[2];
        let odd = on_beat[1] + on_beat[3];
        let (strong, weak) = if even >= odd {
            (even, odd)
        } else {
            (odd, even)
        };
        if enough(strong, weak) {
            let picked = if even >= odd {
                if on_beat[0] >= on_beat[2] { 0 } else { 2 }
            } else if on_beat[1] >= on_beat[3] {
                1
            } else {
                3
            };
            Some(beat + picked as f64 * period)
        } else {
            None
        }
    } else {
        None
    };

    Some(SeedGrid {
        period,
        beat,
        downbeat,
        times,
        gap: median,
        drift,
        offset,
    })
}

/// Positive local maxima over `±PEAK_FRAMES`, adjacent ties merged, lone peaks parabolically placed.
pub(super) fn peaks(logits: &[f32]) -> Vec<f64> {
    let n = logits.len();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for i in 0..n {
        let v = logits[i];
        if !(v > 0.0 && v.is_finite()) {
            continue;
        }
        let lo = i.saturating_sub(PEAK_FRAMES);
        let hi = (i + PEAK_FRAMES).min(n - 1);
        let max = logits[lo..=hi]
            .iter()
            .copied()
            .fold(f32::NEG_INFINITY, f32::max);
        if v != max {
            continue;
        }
        if let Some((_, last)) = merged.last_mut()
            && i == *last + 1
        {
            *last = i;
        } else {
            merged.push((i, i));
        }
    }
    merged
        .into_iter()
        .map(|(start, end)| {
            if start == end && start > 0 && start + 1 < n {
                start as f64
                    + vertex(
                        f64::from(logits[start - 1]),
                        f64::from(logits[start]),
                        f64::from(logits[start + 1]),
                    )
            } else {
                (start + end) as f64 / 2.0
            }
        })
        .collect()
}

/// The 90th percentile of `level`.
fn loud(level: &[f32]) -> f32 {
    if level.is_empty() {
        return 0.0;
    }
    let mut level = level.to_vec();
    let i = level.len() * 9 / 10;
    *level.select_nth_unstable_by(i, f32::total_cmp).1
}

fn mean(sums: &[f64], from: usize, to: usize) -> f64 {
    (sums[to] - sums[from]) / (to - from) as f64
}

fn bels(energy: f64) -> f32 {
    (energy as f32).max(FLOOR).log10()
}

/// O(n) Van Herk / Gil-Werman sliding window maximum of length `w` into `dst`.
fn sliding_max(src: &[f64], w: usize, prefix: &mut [f64], suffix: &mut [f64], dst: &mut [f64]) {
    let m = src.len();
    for i in 0..m {
        prefix[i] = if i.is_multiple_of(w) {
            src[i]
        } else {
            prefix[i - 1].max(src[i])
        };
    }
    for i in (0..m).rev() {
        suffix[i] = if i + 1 == m || (i + 1).is_multiple_of(w) {
            src[i]
        } else {
            suffix[i + 1].max(src[i])
        };
    }
    for (k, out) in dst.iter_mut().enumerate() {
        *out = suffix[k].max(prefix[k + w - 1]);
    }
}

/// Batch onset and bass-hit extraction over `hops`, gating flat hops before `log10`.
fn onsets_and_hits(
    all: &[f64],
    low: &[f64],
    high: &[f64],
    hops: usize,
    collect_hits: bool,
) -> (Vec<f32>, Vec<f32>) {
    let mut onsets = vec![0.0f32; hops];
    let mut hits = if collect_hits {
        vec![0.0f32; hops]
    } else {
        Vec::new()
    };
    let first_valid = RECENT_HOPS + BEFORE_HOPS - 1;
    if hops <= first_valid {
        return (onsets, hits);
    }
    let count = hops - first_valid;
    let window_len = BEFORE_HOPS - RECENT_HOPS + 1;
    let energy_count = hops - RECENT_HOPS + 1;
    let max_span = count + window_len - 1;
    let mut band_energy = vec![0.0f64; energy_count];
    let mut band_loudest = vec![0.0f64; count];
    let mut prefix = vec![0.0f64; max_span];
    let mut suffix = vec![0.0f64; max_span];
    let mut rise_total = vec![0.0f32; count];
    let width = RECENT_HOPS as f64;
    let floor = f64::from(FLOOR) * width;
    let cap = MAX_RISE - MIN_RISE;

    let mut accumulate = |sums: &[f64], store_hits: bool| {
        for ((dst, &hi), &lo) in band_energy
            .iter_mut()
            .zip(&sums[RECENT_HOPS..RECENT_HOPS + energy_count])
            .zip(&sums[..energy_count])
        {
            *dst = hi - lo;
        }
        sliding_max(
            &band_energy[..max_span],
            window_len,
            &mut prefix,
            &mut suffix,
            &mut band_loudest,
        );
        for k in 0..count {
            let now = band_energy[k + BEFORE_HOPS];
            let loudest = band_loudest[k].max(0.0);
            if store_hits {
                hits[first_valid + k] = (now - loudest).max(0.0) as f32;
            }
            let a = now.max(floor);
            let b = loudest.max(floor);
            if a <= b * MIN_RISE_RATIO {
                continue;
            }
            if a >= b * MAX_RISE_RATIO {
                rise_total[k] += cap;
            } else {
                let delta = bels(now / width) - bels(loudest / width);
                rise_total[k] += (delta.min(MAX_RISE) - MIN_RISE).max(0.0);
            }
        }
    };
    accumulate(all, false);
    accumulate(low, collect_hits);
    accumulate(high, false);

    let mut last = 0.0f32;
    for (out, &current) in onsets[first_valid..].iter_mut().zip(&rise_total) {
        *out = (current - last).max(0.0);
        last = current;
    }
    (onsets, hits)
}

/// Moving-average linear power clamped to `FLOOR`, deferring `log10` to the ~30 summary points.
fn smooth_power(sums: &[f64], hops: usize) -> Vec<f32> {
    if hops == 0 {
        return Vec::new();
    }
    let half = SMOOTH_HOPS / 2;
    if hops <= SMOOTH_HOPS {
        return (0..hops)
            .map(|i| (mean(sums, i.saturating_sub(half), (i + half).min(hops)) as f32).max(FLOOR))
            .collect();
    }
    let mut out = vec![0.0f32; hops];
    for (i, slot) in out[..half].iter_mut().enumerate() {
        *slot = (mean(sums, 0, i + half) as f32).max(FLOOR);
    }
    let interior = hops - SMOOTH_HOPS;
    let inv_width = 1.0 / SMOOTH_HOPS as f64;
    for ((slot, &hi), &lo) in out[half..half + interior]
        .iter_mut()
        .zip(&sums[SMOOTH_HOPS..SMOOTH_HOPS + interior])
        .zip(&sums[..interior])
    {
        *slot = (((hi - lo) * inv_width) as f32).max(FLOOR);
    }
    let tail_start = hops - half;
    for (j, slot) in out[tail_start..].iter_mut().enumerate() {
        *slot = (mean(sums, tail_start - half + j, hops) as f32).max(FLOOR);
    }
    out
}

fn fade_out(power: &[f32], loud: f32, hop: usize, second: usize) -> f64 {
    if power
        .last()
        .is_none_or(|&end| 10.0 * end.log10() > loud - FADED_DB)
    {
        return 0.0;
    }
    let peaks: Vec<f32> = power
        .rchunks_exact(second)
        .map(|s| 10.0 * s.iter().copied().fold(FLOOR, f32::max).log10())
        .collect();
    let Some(last) = peaks.len().checked_sub(HELD_SECS) else {
        return 0.0;
    };
    let floor = loud - HISS_DB;
    let held = |from: usize| {
        let (low, high) = peaks[from..from + HELD_SECS]
            .iter()
            .fold((f32::MAX, f32::MIN), |(l, h), &p| (l.min(p), h.max(p)));
        high >= floor && high - low <= (HELD_SECS - 1) as f32 * FADE_DB_PER_SEC
    };
    let mut secs = (0..=last)
        .find(|&from| held(from))
        .unwrap_or(peaks.len() - 1);
    let mut loudest = f32::MIN;
    for (j, &peak) in peaks.iter().enumerate().take(secs) {
        if peak < loudest - SWELL_DB {
            secs = j;
            break;
        }
        loudest = loudest.max(peak);
    }
    while secs > 0 && peaks[secs] - peaks[0] < secs as f32 * FADE_DB_PER_SEC {
        secs -= 1;
    }
    (secs * second * hop) as f64
}

fn downbeat(hits: &[f32], (period, first): (f64, f64)) -> Option<f64> {
    let bar = (BAR_BEATS * period, first);
    let weights: [f64; 4] = std::array::from_fn(|p| near(hits, bar, p as f64 / 4.0));
    let mut sorted = weights;
    sorted.sort_by(|a, b| b.total_cmp(a));
    let p = weights.iter().position(|&w| w == sorted[0])?;
    (sorted[0] > BAR_CLARITY * sorted[1]).then_some(first + p as f64 * period)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn autocorr_lag4_avx2(d: &[f32], lag: usize) -> [f64; 4] {
    use std::arch::x86_64::*;
    let n = d.len();
    debug_assert!(lag + 3 < n);
    let len = n - (lag + 3);
    let ptr = d.as_ptr();
    let mut acc0 = _mm256_setzero_ps();
    let mut acc1 = _mm256_setzero_ps();
    let mut acc2 = _mm256_setzero_ps();
    let mut acc3 = _mm256_setzero_ps();
    let mut i = 0;
    while i + 8 <= len {
        // SAFETY: `i + lag + 3 + 8 <= len + lag + 3 == n`, so all five 8-float unaligned loads are in bounds of `d`.
        unsafe {
            let a = _mm256_loadu_ps(ptr.add(i));
            acc0 = _mm256_fmadd_ps(a, _mm256_loadu_ps(ptr.add(i + lag)), acc0);
            acc1 = _mm256_fmadd_ps(a, _mm256_loadu_ps(ptr.add(i + lag + 1)), acc1);
            acc2 = _mm256_fmadd_ps(a, _mm256_loadu_ps(ptr.add(i + lag + 2)), acc2);
            acc3 = _mm256_fmadd_ps(a, _mm256_loadu_ps(ptr.add(i + lag + 3)), acc3);
        }
        i += 8;
    }
    // SAFETY: `avx2` target feature is enabled on this function.
    let mut s0 = f64::from(unsafe { super::hsum_f32x8_avx2(acc0) });
    // SAFETY: `avx2` target feature is enabled on this function.
    let mut s1 = f64::from(unsafe { super::hsum_f32x8_avx2(acc1) });
    // SAFETY: `avx2` target feature is enabled on this function.
    let mut s2 = f64::from(unsafe { super::hsum_f32x8_avx2(acc2) });
    // SAFETY: `avx2` target feature is enabled on this function.
    let mut s3 = f64::from(unsafe { super::hsum_f32x8_avx2(acc3) });
    for k in i..len {
        let a = f64::from(d[k]);
        s0 += a * f64::from(d[k + lag]);
        s1 += a * f64::from(d[k + lag + 1]);
        s2 += a * f64::from(d[k + lag + 2]);
        s3 += a * f64::from(d[k + lag + 3]);
    }
    for k in len..n - lag {
        s0 += f64::from(d[k]) * f64::from(d[k + lag]);
    }
    for k in len..n - (lag + 1) {
        s1 += f64::from(d[k]) * f64::from(d[k + lag + 1]);
    }
    for k in len..n - (lag + 2) {
        s2 += f64::from(d[k]) * f64::from(d[k + lag + 2]);
    }
    [s0, s1, s2, s3]
}

fn autocorr_lag_scalar(d: &[f32], lag: usize) -> f64 {
    let n = d.len();
    let (mut s0, mut s1, mut s2, mut s3) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
    let (a_chunks, a_rem) = d[..n - lag].as_chunks::<4>();
    let (b_chunks, b_rem) = d[lag..].as_chunks::<4>();
    for (ac, bc) in a_chunks.iter().zip(b_chunks) {
        s0 += f64::from(ac[0]) * f64::from(bc[0]);
        s1 += f64::from(ac[1]) * f64::from(bc[1]);
        s2 += f64::from(ac[2]) * f64::from(bc[2]);
        s3 += f64::from(ac[3]) * f64::from(bc[3]);
    }
    for (&x, &y) in a_rem.iter().zip(b_rem) {
        s0 += f64::from(x) * f64::from(y);
    }
    (s0 + s1) + (s2 + s3)
}

fn beats(onsets: &[f32], hits: &[f32], hops_per_sec: f64, speed: f64) -> Option<(f64, f64)> {
    let n = onsets.len();
    let per_lag = 60.0 * hops_per_sec / speed;
    let min_lag = (per_lag / MAX_BPM).floor() as usize;
    let max_lag = (per_lag / MIN_BPM).ceil() as usize;
    if min_lag <= SEARCH_HOPS as usize || n < 4 * max_lag {
        return None;
    }
    let blurred = spread(onsets);
    let average = total(&blurred) / n as f64;
    let d: Vec<f32> = blurred
        .iter()
        .map(|&o| (f64::from(o) - average) as f32)
        .collect();
    let power: f64 = d
        .iter()
        .map(|&x| {
            let v = f64::from(x);
            v * v
        })
        .sum();
    if power <= 0.0 {
        return None;
    }
    let inv_power = n as f64 / power;
    let prior = |lag: usize| {
        let octaves = (per_lag / lag as f64 / LIKELY_BPM).log2();
        (-0.5 * octaves * octaves).exp()
    };
    let mut best_lag: Option<(usize, f64, f64)> = None;
    let mut consider = |lag: usize, sum: f64| {
        let c = sum * inv_power / (n - lag) as f64;
        let score = c * prior(lag);
        if best_lag.is_none_or(|(_, _, bs)| score.total_cmp(&bs) != std::cmp::Ordering::Less) {
            best_lag = Some((lag, c, score));
        }
    };
    let mut lag = min_lag;
    #[cfg(target_arch = "x86_64")]
    if super::has_avx2_fma() {
        while lag + 3 <= max_lag {
            // SAFETY: `has_avx2_fma()` verified AVX2+FMA support and `lag + 3 <= max_lag < n`.
            let sums = unsafe { autocorr_lag4_avx2(&d, lag) };
            for (j, sum) in sums.into_iter().enumerate() {
                consider(lag + j, sum);
            }
            lag += 4;
        }
    }
    while lag <= max_lag {
        consider(lag, autocorr_lag_scalar(&d, lag));
        lag += 1;
    }
    let (lag, pulse, _) = best_lag?;
    if pulse < MIN_PULSE {
        return None;
    }
    let mut beat = grid(onsets, &blurred, lag as f64)?;
    let mut on = near(onsets, beat, 0.0);
    if near(onsets, beat, 1.0 / 3.0).min(near(onsets, beat, 2.0 / 3.0)) >= THIRDS * on {
        let fine = finer(onsets, &blurred, beat.0 * 2.0 / 3.0, min_lag)?;
        let per_beat = |g: (f64, f64)| near(hits, g, 0.0) * g.0;
        if per_beat(fine) <= per_beat(beat) {
            return None;
        }
        beat = fine;
        on = near(onsets, beat, 0.0);
    }
    if near(onsets, beat, 0.5) >= HALF * on && near(hits, beat, 0.5) >= HALF * near(hits, beat, 0.0)
    {
        beat = finer(onsets, &blurred, beat.0 / 2.0, min_lag)?;
    }
    steady(onsets, beat, hops_per_sec)
}

fn finer(onsets: &[f32], blurred: &[f32], lag: f64, min_lag: usize) -> Option<(f64, f64)> {
    (lag >= min_lag as f64)
        .then(|| grid(onsets, blurred, lag))
        .flatten()
}

fn near(of: &[f32], (period, anchor): (f64, f64), shift: f64) -> f64 {
    centres(of, (period, anchor + shift * period))
        .into_iter()
        .map(|t| t.mass)
        .sum()
}

fn total(x: &[f32]) -> f64 {
    x.iter().map(|&o| f64::from(o)).sum()
}

fn grid(onsets: &[f32], blurred: &[f32], lag: f64) -> Option<(f64, f64)> {
    let (mid, half) = ((onsets.len() / 2) as i32, lag as i32 / 2);
    let (_, rough) = best(blurred, [lag], mid - half..=mid + half)?;
    let periods = (-50 * SEARCH_HOPS..=50 * SEARCH_HOPS).map(|step| lag + f64::from(step) / 50.0);
    let anchors = rough - ANCHOR_HOPS..=rough + ANCHOR_HOPS;
    let (period, anchor) = best(blurred, periods, anchors)?;
    let mut g = (period, f64::from(anchor));
    for _ in 0..2 {
        let teeth = centres(onsets, g);
        g = fit(teeth.len(), |i| (teeth[i].k, teeth[i].at, teeth[i].mass))?;
    }
    Some(g)
}

/// Snaps `grid` within `±PHASE_HOPS` onto attack onsets, keeping its period fixed.
fn phased(onsets: &[f32], (period, anchor): (f64, f64)) -> Option<(f64, f64)> {
    if onsets.is_empty() {
        return None;
    }
    let near = anchor.round() as i32;
    let blurred = spread(onsets);
    let anchors = (near - PHASE_HOPS)..=(near + PHASE_HOPS);
    let width = (*anchors.end() - *anchors.start()) as usize + 1;
    let mut scores = vec![0.0f32; width];
    comb_range(&blurred, period, anchors.clone(), &mut scores);
    let (peak, &peak_score) = scores
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))?;
    let rough = *anchors.start() + peak as i32;
    let mean = scores.iter().sum::<f32>() / scores.len() as f32;
    if (rough - near).abs() >= PHASE_HOPS || peak_score <= PHASE_CONTRAST * mean {
        return None;
    }
    let teeth = centres(onsets, (period, f64::from(rough)));
    if !sound(&teeth) {
        return None;
    }
    let (mass, off) = teeth.iter().fold((0.0, 0.0), |(m, o), t| {
        (m + t.mass, o + t.mass * (t.at - t.k * period))
    });
    let bound = f64::from(PHASE_HOPS);
    Some((period, anchor + (off / mass - anchor).clamp(-bound, bound)))
}

fn sound(teeth: &[Tooth]) -> bool {
    if teeth.is_empty() {
        return false;
    }
    let typical = teeth.iter().map(|t| t.mass).sum::<f64>() / teeth.len() as f64;
    teeth.iter().filter(|t| t.mass >= typical / 2.0).count() >= MIN_BEATS
}

fn first_beat((period, anchor): (f64, f64)) -> (f64, f64) {
    (period, anchor.rem_euclid(period))
}

fn steady(onsets: &[f32], grid: (f64, f64), hops_per_sec: f64) -> Option<(f64, f64)> {
    let n = onsets.len();
    let (period, anchor) = grid;
    let teeth = centres(onsets, grid);
    if !sound(&teeth) {
        return None;
    }
    let off_beats = centres(onsets, (period, anchor + period / 2.0));
    let stretches = ((n as f64 / (STRETCH_SECS * hops_per_sec)).round() as usize).max(1);
    let share = total(onsets) / (2 * stretches) as f64;
    let (mut kept, mut lost, mut ends_off) = (0.0, 0.0, false);
    for i in 0..stretches {
        let hops = i * n / stretches..(i + 1) * n / stretches;
        let mass = total(&onsets[hops.clone()]);
        let keeps = |teeth: &[Tooth], anchor: f64| {
            let (on, off) = teeth
                .iter()
                .filter(|t| hops.contains(&(t.at as usize)))
                .fold((0.0, 0.0), |(on, off), t| {
                    (on + t.mass, off + t.mass * (t.at - (anchor + t.k * period)))
                });
            on / mass * period / (2.0 * CENTRE_HOPS + 1.0) >= MIN_CLARITY
                && (off / on).abs() <= STEADY_HOPS
        };
        if mass < share {
            continue;
        } else if keeps(&teeth, anchor) {
            kept += mass;
            ends_off = false;
        } else if kept > 0.0 && keeps(&off_beats, anchor + period / 2.0) {
            lost += mass;
            ends_off = true;
        } else {
            return None;
        }
    }
    (!ends_off && kept >= KEPT_SHARE * (kept + lost)).then(|| first_beat(grid))
}

fn best(
    onsets: &[f32],
    periods: impl IntoIterator<Item = f64>,
    anchors: RangeInclusive<i32>,
) -> Option<(f64, i32)> {
    let base = *anchors.start();
    let upper = *anchors.end();
    if upper < base {
        return None;
    }
    let width = (upper - base) as usize + 1;
    let mut scores = vec![0.0f32; width];
    let mut best_found: Option<(f32, f64, i32)> = None;
    for period in periods {
        comb_range(onsets, period, anchors.clone(), &mut scores);
        for (delta, &score) in scores.iter().enumerate() {
            let anchor = base + delta as i32;
            if best_found.is_none_or(|(best_score, _, _)| {
                score.total_cmp(&best_score) != std::cmp::Ordering::Less
            }) {
                best_found = Some((score, period, anchor));
            }
        }
    }
    best_found.map(|(_, period, anchor)| (period, anchor))
}

/// Gathers comb sums for every contiguous anchor in `anchors` at once, exact under integer shift.
fn comb_range(onsets: &[f32], period: f64, anchors: RangeInclusive<i32>, scores: &mut [f32]) {
    scores.fill(0.0);
    let n = onsets.len();
    let width = scores.len();
    if n == 0 || width == 0 || !period.is_finite() || period <= 0.0 {
        return;
    }
    let base = *anchors.start();
    let upper = *anchors.end();
    let mut k = (-f64::from(upper) / period).ceil();
    loop {
        let raw = f64::from(base) + k * period;
        // `(raw + 0.5).floor()` stays exact under integer shift even at half-integers.
        let at0 = (raw + 0.5).floor() as isize;
        if at0 >= n as isize {
            return;
        }
        let d_min = if raw < 0.0 { (-raw).ceil() as usize } else { 0 };
        let max_shift = n as isize - 1 - at0;
        if max_shift >= 0 {
            let d_max = (width - 1).min(max_shift as usize);
            if d_min <= d_max && at0 + d_min as isize >= 0 {
                let src_start = (at0 + d_min as isize) as usize;
                let len = d_max - d_min + 1;
                for (dst, &src) in scores[d_min..d_min + len]
                    .iter_mut()
                    .zip(&onsets[src_start..src_start + len])
                {
                    *dst += src;
                }
            }
        }
        k += 1.0;
    }
}

struct Tooth {
    k: f64,
    at: f64,
    mass: f64,
}

fn centres(onsets: &[f32], (period, anchor): (f64, f64)) -> Vec<Tooth> {
    if onsets.is_empty() || !(period > 0.0 && period.is_finite() && anchor.is_finite()) {
        return Vec::new();
    }
    let last = onsets.len() as f64 - 1.0;
    let from = (-anchor / period).ceil();
    let to = ((last - anchor) / period).floor();
    if from > to || to - from > last {
        return Vec::new();
    }
    (from as i64..=to as i64)
        .filter_map(|k| {
            let k = k as f64;
            let beat = anchor + k * period;
            let first = (beat - CENTRE_HOPS).ceil().max(0.0) as usize;
            let final_hop = (beat + CENTRE_HOPS).floor().min(last) as usize;
            if first > final_hop {
                return None;
            }
            let (mass, moment) = (first..=final_hop).fold((0.0, 0.0), |(mass, moment), i| {
                let o = f64::from(onsets[i]);
                (mass + o, moment + o * i as f64)
            });
            (mass > 0.0).then(|| Tooth {
                k,
                at: moment / mass,
                mass,
            })
        })
        .collect()
}

/// Weighted least-squares grid `(period, anchor)` through `count` `(k, at, weight)` points.
fn fit(count: usize, point: impl Fn(usize) -> (f64, f64, f64)) -> Option<(f64, f64)> {
    let (mut w, mut x, mut y) = (0.0, 0.0, 0.0);
    for i in 0..count {
        let (k, at, mass) = point(i);
        w += mass;
        x += mass * k;
        y += mass * at;
    }
    if w <= 0.0 {
        return None;
    }
    (x, y) = (x / w, y / w);
    let (mut cov, mut var) = (0.0, 0.0);
    for i in 0..count {
        let (k, at, mass) = point(i);
        cov += mass * (k - x) * (at - y);
        var += mass * (k - x) * (k - x);
    }
    if var <= 0.0 {
        return None;
    }
    let period = cov / var;
    (period > 0.0).then_some((period, y - period * x))
}

fn spread(onsets: &[f32]) -> Vec<f32> {
    let n = onsets.len();
    if n == 0 {
        return Vec::new();
    }
    let edge = |i: usize| -> f32 {
        (i.saturating_sub(SPREAD_HOPS)..(i + SPREAD_HOPS + 1).min(n))
            .map(|j| onsets[j] * (SPREAD_HOPS + 1 - i.abs_diff(j)) as f32)
            .sum()
    };
    let mut out = vec![0.0f32; n];
    if n > 2 * SPREAD_HOPS {
        for (dst, w) in out[SPREAD_HOPS..n - SPREAD_HOPS]
            .iter_mut()
            .zip(onsets.windows(2 * SPREAD_HOPS + 1))
        {
            *dst = (w[0] + w[8])
                + 2.0 * (w[1] + w[7])
                + 3.0 * (w[2] + w[6])
                + 4.0 * (w[3] + w[5])
                + 5.0 * w[4];
        }
        for i in 0..SPREAD_HOPS {
            out[i] = edge(i);
            out[n - 1 - i] = edge(n - 1 - i);
        }
    } else {
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = edge(i);
        }
    }
    out
}

/// Shared beat timeline across a synced blend: outgoing tempo, linear ramp, then incoming tempo.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct TempoClock {
    pub(super) first: f64,
    pub(super) out_period: f64,
    pub(super) in_period: f64,
    pub(super) ramp_from: f64,
    pub(super) ramp_to: f64,
    pub(super) end: f64,
}

impl TempoClock {
    pub(super) fn ramp_start(self) -> f64 {
        (self.ramp_from - self.first) * self.out_period
    }

    pub(super) fn ramp_end(self) -> f64 {
        self.ramp_start()
            + 2.0 * (self.ramp_to - self.ramp_from) / (1.0 / self.out_period + 1.0 / self.in_period)
    }

    pub(super) fn frames(self) -> f64 {
        self.ramp_end() + (self.end - self.ramp_to) * self.in_period
    }

    pub(super) fn frame_at(self, beats: f64) -> f64 {
        if beats <= self.ramp_from {
            return (beats - self.first) * self.out_period;
        }
        if beats >= self.ramp_to {
            return self.ramp_end() + (beats - self.ramp_to) * self.in_period;
        }
        let (t1, ko, u) = (
            self.ramp_start(),
            1.0 / self.out_period,
            beats - self.ramp_from,
        );
        t1 + 2.0 * u
            / (ko
                + (ko * ko + 2.0 * (1.0 / self.in_period - ko) * u / (self.ramp_end() - t1)).sqrt())
    }

    pub(super) fn period_at(self, frame: f64) -> f64 {
        let (t1, t2) = (self.ramp_start(), self.ramp_end());
        if frame <= t1 {
            return self.out_period;
        }
        if frame >= t2 {
            return self.in_period;
        }
        let ko = 1.0 / self.out_period;
        1.0 / (ko + (1.0 / self.in_period - ko) * (frame - t1) / (t2 - t1))
    }

    /// Outgoing stays at 1.0 until the ramp, incoming settles to 1.0 after it.
    pub(super) fn decks(self) -> Option<Decks> {
        let (out, into) = (
            self.out_period / self.in_period,
            self.in_period / self.out_period,
        );
        let (t1, t2) = (self.ramp_start(), self.ramp_end());
        if !t1.is_finite() || !t2.is_finite() || t2 <= t1.max(0.0) {
            return None;
        }
        // Zero-lead blends with no pickup start ramping at frame 0, skipping a zero-width lead.
        let (out_pts, in_pts): (&[stretch::Point], &[stretch::Point]) = if t1 > 1e-6 {
            (
                &[(0.0, 1.0), (t1, 1.0), (t2, out)],
                &[(0.0, into), (t1, into), (t2, 1.0)],
            )
        } else {
            (&[(0.0, 1.0), (t2, out)], &[(0.0, into), (t2, 1.0)])
        };
        Some(Decks {
            outgoing: Stretch::new(out_pts)?,
            incoming: Stretch::new(in_pts)?,
        })
    }
}

/// Pair of `Stretch` curves locking both tracks onto one beat clock.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Decks {
    pub(super) outgoing: Stretch,
    pub(super) incoming: Stretch,
}

/// How a blend is mixed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Style {
    Blend {
        trade: Option<(usize, usize)>,
    },
    Sweep {
        skew: bool,
    },
    Echo {
        beat: usize,
    },
    /// A plain crossfade along this curve, for skips, fallbacks and the crossfade setting.
    Fade(FadeCurve),
}

impl Style {
    pub(super) const CROSSFADE: Self = Self::Fade(FadeCurve::EqualPower);
}

/// Planned blend of `frames` output frames starting at tail frame `start`.
#[derive(Debug)]
pub(super) struct Mix {
    pub(super) frames: usize,
    pub(super) start: usize,
    pub(super) decks: Option<Decks>,
    pub(super) style: Style,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Landing {
    Beat,
    Bar,
    Phrase,
}

impl Landing {
    fn label(self) -> &'static str {
        match self {
            Self::Beat => "on the beat",
            Self::Bar => "on the bar",
            Self::Phrase => "a phrase on the bar",
        }
    }
}

/// Bars of lead-in, tempo ramp, and settle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Layout {
    pub(super) lead: usize,
    pub(super) ramp: usize,
    pub(super) settle: usize,
}

#[derive(Debug)]
pub(super) struct Synced {
    pub(super) layout: Layout,
    pub(super) landing: Landing,
    pub(super) start: usize,
    pub(super) frames: usize,
    pub(super) stretched: Option<(TempoClock, Decks)>,
    pub(super) trade: (usize, usize),
}

/// Vocal boundaries around a blend, in frames from each edge, plus whether timed lyrics gave `last`.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Voices {
    pub(super) last: Option<f64>,
    pub(super) first: Option<f64>,
    pub(super) timed: bool,
}

impl Voices {
    /// Reads vocal positions from timed lyrics first, falling back to analysed `Voice` spans.
    pub(super) fn new(
        sung: &Sung,
        tail: &Analysis,
        intro: &Analysis,
        tail_end: f64,
        intro_start: f64,
        rate: f64,
    ) -> Self {
        let lyric = sung.current.as_ref().and_then(|spans| {
            let end = spans.iter().map(|s| s.end).reduce(f64::max)?;
            Some(((tail_end - end) * rate).max(0.0))
        });
        let timed = lyric.is_some();
        let last = lyric.or_else(|| {
            tail.voice.map(|v| match v {
                Voice::Unsung => tail.frames as f64,
                Voice::Sung { last, .. } => (tail.frames as f64 - last).max(0.0),
            })
        });
        let first = sung
            .next
            .as_ref()
            .and_then(|spans| {
                let start = spans
                    .iter()
                    .filter(|s| s.end > intro_start)
                    .map(|s| s.start)
                    .reduce(f64::min)?;
                Some(((start - intro_start) * rate).max(0.0))
            })
            .or_else(|| {
                intro.voice.map(|v| match v {
                    Voice::Unsung => intro.frames as f64,
                    Voice::Sung { first, .. } => first.max(0.0),
                })
            });
        Self { last, first, timed }
    }

    pub(super) fn known(self) -> bool {
        self.first.is_some() && self.last.is_some()
    }

    pub(super) fn longest(self, rate: f64) -> Option<f64> {
        Some(self.first? + self.last? + self.slack(rate))
    }

    /// True if incoming singing begins no earlier than outgoing singing ends within `frames`.
    pub(super) fn apart(
        self,
        tail: f64,
        frames: f64,
        out: impl FnOnce(f64) -> f64,
        into: impl FnOnce(f64) -> f64,
        rate: f64,
    ) -> bool {
        let (Some(first), Some(last)) = (self.first, self.last) else {
            return true;
        };
        into(first) >= (out(tail - last) - self.slack(rate)).min(frames)
    }

    fn slack(self, rate: f64) -> f64 {
        if self.timed {
            SUNG_SLACK_SECS * rate
        } else {
            0.0
        }
    }
}

/// Plans a blend within `room` frames before `tail`'s end, song-second rate `rate`.
pub(super) fn plan(
    tail: &Analysis,
    intro: &Analysis,
    rate: f64,
    room: usize,
    voices: Voices,
    can_stretch: bool,
) -> Mix {
    let (from, to) = (
        tail.tone.as_ref().and_then(Tone::key),
        intro.tone.as_ref().and_then(Tone::key),
    );
    let heard = harmony(from, to);
    let (frames, start, decks, style, how, shape) =
        if let Some(s) = synced(tail, intro, rate, room, voices, heard, can_stretch) {
            let Layout { lead, ramp, settle } = s.layout;
            let style = Style::Blend {
                trade: (tail.bass && intro.bass).then_some(s.trade),
            };
            let total = lead + ramp + settle;
            let shape = match &s.stretched {
                Some((clock, _)) => format!(
                    "{lead}+{ramp}+{settle} bars, speeds {:.3} to {:.3}",
                    clock.in_period / clock.out_period,
                    clock.out_period / clock.in_period
                ),
                None => format!("{total} {} as is", if total == 1 { "bar" } else { "bars" }),
            };
            (
                s.frames,
                s.start,
                s.stretched.map(|(_, d)| d),
                style,
                s.landing.label(),
                shape,
            )
        } else {
            let longest = (MAX_SECS * rate)
                .min(room as f64)
                .min(half(tail.frames as f64, SHORT_TAIL_SECS, rate))
                .min(half(intro.frames as f64, SHORT_INTRO_SECS, rate))
                .max(0.0);
            let shortest = (MIN_SECS * rate).min(longest);
            let sung = voices.longest(rate).unwrap_or(f64::INFINITY);
            let (length, style, how) = if let Some((found, beat)) = tail.echo(longest.min(sung)) {
                (
                    found,
                    Style::Echo {
                        beat: beat.round() as usize,
                    },
                    "echoed out",
                )
            } else if shortest <= sung {
                let beatless = tail.beats.is_none() || intro.beats.is_none();
                // A beaten sweep runs over two bars up to 8 s rather than collapsing to 3 s.
                let sweep_aim = if beatless || heard == Harmony::Detuned {
                    0.0
                } else {
                    (2.0 * BAR_BEATS * tail.beats.map_or(0.0, |b| b.period)).min(8.0 * rate)
                };
                let build = if heard == Harmony::Detuned {
                    0.0
                } else {
                    intro.build
                };
                let len = tail
                    .outro
                    .max(build)
                    .max(sweep_aim)
                    .max(shortest)
                    .min(longest)
                    .min(sung);
                let style = if beatless {
                    Style::Blend {
                        trade: (tail.bass && intro.bass).then(|| trade_unsynced(intro, len, rate)),
                    }
                } else {
                    Style::Sweep { skew: false }
                };
                (len, style, "not aligned")
            } else {
                (shortest, Style::Sweep { skew: true }, "sung over")
            };
            let frames = length as usize;
            let start = tail.frames.saturating_sub(frames);
            (frames, start, None, style, how, "unsynced".to_owned())
        };

    let tempo_text = |period: f64| format!("{:.1}", 60.0 * rate / period);
    let bpm = |b: Option<Beats>, folded: Option<f64>| {
        b.map_or("no".to_owned(), |b| {
            let extra = folded
                .filter(|&f| (f - b.period).abs() > 1e-6)
                .map_or(String::new(), |f| format!(" ({})", tempo_text(f)));
            let bars = if b.downbeat.is_some() { " in bars" } else { "" };
            format!("{}{extra}{bars}", tempo_text(b.period))
        })
    };
    let folded_in = tail
        .beats
        .and_then(|out| intro.beats.map(|next| fold(next.period, out.period)));
    let mixed = match style {
        Style::Blend { trade: None } => "blend",
        Style::Blend { trade: Some(_) } => "blend, bass traded",
        Style::Sweep { skew: false } => "sweep",
        Style::Sweep { skew: true } => "skewed sweep",
        Style::Echo { .. } => "echo out",
        Style::Fade(_) => "crossfade",
    };
    let voices_note = voices
        .longest(rate)
        .map_or("unknown".to_owned(), |l| format!("{:.1} s", l / rate));
    let note = format!(
        "Automix: {mixed}, {} BPM into {} BPM, {how}, {shape}, {} into {} {heard}, room {:.1} s, voices fit {voices_note}",
        bpm(tail.beats, None),
        bpm(intro.beats, folded_in),
        Key::name(from),
        Key::name(to),
        room as f64 / rate
    );
    log::debug!("{:.1} s {note}", frames as f64 / rate);
    Mix {
        frames,
        start,
        decks,
        style,
    }
}

/// Finds the first bar/beat layout fitting room, windows, and vocals within `MAX_GAP`.
pub(super) fn synced(
    tail: &Analysis,
    intro: &Analysis,
    rate: f64,
    room: usize,
    voices: Voices,
    heard: Harmony,
    can_stretch: bool,
) -> Option<Synced> {
    if !rate.is_finite() || rate <= 0.0 {
        return None;
    }
    let (out, next) = (tail.beats?, intro.beats?);
    let (po, end) = (out.period, tail.frames as f64);
    // Guard against corrupt persisted periods outside plausible tempi before dividing.
    let sane_period = (60.0 * rate / 600.0)..=(60.0 * rate / 15.0);
    if !sane_period.contains(&po) || !sane_period.contains(&next.period) {
        return None;
    }
    let pi = fold(next.period, po);
    if (po / pi).max(pi / po) > 1.0 + MAX_GAP {
        return None;
    }
    let span = SPAN_SECS * rate;
    let out_span = half(end, TAIL_SECS, rate);
    let in_span = span
        .min(intro.frames as f64)
        .min(half(intro.frames as f64, INTRO_SECS, rate));
    let in_beats_per_clock = pi / next.period;
    // When incoming folds down to match a faster outgoing, whole incoming bars span multiple clock bars.
    let bar_multiple = if in_beats_per_clock < 0.75 {
        ((1.0 / in_beats_per_clock).round() as usize).clamp(1, PHRASES[0])
    } else {
        1
    };
    let most = if voices.known() && heard != Harmony::Apart {
        PHRASES[0]
    } else {
        UNSUNG_BARS
    };
    let candidates = layouts(
        (60.0 * rate / po - 60.0 * rate / pi).abs(),
        most,
        heard == Harmony::Detuned,
        tail.outro.min(MAX_SECS * rate) / (BAR_BEATS * po),
    );

    let fit = |o0: f64, step: f64, d: f64, barred: bool, trying: &[Layout]| -> Option<Synced> {
        let mut failed_as_is = HashSet::new();
        let mut attempt = |layout: Layout, as_is_only: bool| -> Option<Synced> {
            let bars = layout.lead + layout.ramp + layout.settle;
            if barred && bar_multiple > 1 && !bars.is_multiple_of(bar_multiple) {
                return None;
            }
            let beats = BAR_BEATS * bars as f64;
            let as_is = (1.0 / po - 1.0 / pi).abs() * (d + beats * po) <= MAX_DRIFT;
            if (as_is_only || !can_stretch) && !as_is {
                return None;
            }
            if as_is && failed_as_is.contains(&bars) {
                return None;
            }
            let k = ((end - beats * po - o0) / step).floor();
            if k < 0.0 {
                if as_is {
                    failed_as_is.insert(bars);
                }
                return None;
            }
            let landing = o0 + k * step;
            let last = landing + beats * po;
            let (start, stretched) = if as_is {
                ((landing - d).round() as isize, None)
            } else {
                let start = (landing - d / pi * po).round() as isize;
                let clock = TempoClock {
                    first: (start as f64 - landing) / po,
                    out_period: po,
                    in_period: pi,
                    ramp_from: BAR_BEATS * layout.lead as f64,
                    ramp_to: BAR_BEATS * (layout.lead + layout.ramp) as f64,
                    end: beats,
                };
                let decks = clock.decks()?;
                (start, Some((clock, decks)))
            };
            if start < 0 {
                if as_is {
                    failed_as_is.insert(bars);
                }
                return None;
            }
            let start = start as usize;
            let s = start as f64;
            let frames = stretched
                .as_ref()
                .map_or(last - s, |(clock, _)| clock.frames())
                .round() as usize;
            let in_song = stretched.as_ref().map_or(frames as f64, |(_, decks)| {
                decks.incoming.song_frames(frames as f64)
            });
            if s < end - room as f64
                || s < end - span
                || last - s > out_span
                || in_song > in_span
                || !voices.apart(
                    end,
                    frames as f64,
                    |f| {
                        stretched
                            .as_ref()
                            .map_or(f - s, |(_, decks)| decks.outgoing.played_frames(f - s))
                    },
                    |f| {
                        stretched
                            .as_ref()
                            .map_or(f, |(_, decks)| decks.incoming.played_frames(f))
                    },
                    rate,
                )
            {
                if as_is {
                    failed_as_is.insert(bars);
                }
                return None;
            }
            // A 1-bar blend trades mid-bar rather than at its final frame.
            let traded = if bars == 1 {
                BAR_BEATS / 2.0
            } else {
                BAR_BEATS * traded_bar(layout, bars, as_is, barred, bar_multiple) as f64
            };
            let at = stretched
                .as_ref()
                .map_or(d + traded * po, |(clock, _)| clock.frame_at(traded));
            let over = stretched
                .as_ref()
                .map_or(po, |(clock, _)| clock.period_at(at))
                / 2.0;
            let landed = if barred {
                if PHRASES.contains(&bars) && heard != Harmony::Detuned {
                    Landing::Phrase
                } else {
                    Landing::Bar
                }
            } else {
                Landing::Beat
            };
            Some(Synced {
                layout,
                landing: landed,
                start,
                frames,
                stretched,
                trade: trade_ending(at, over, frames as f64),
            })
        };
        for &layout in trying {
            if let Some(found) = attempt(layout, false) {
                return Some(found);
            }
        }
        // Slow tempi with tight voices still sync cleanly over one bar when tempi already agree.
        if bar_multiple == 1
            && BAR_BEATS * po >= 2.0 * rate
            && let Some(found) = attempt(
                Layout {
                    lead: 0,
                    ramp: 0,
                    settle: 1,
                },
                true,
            )
        {
            return Some(found);
        }
        None
    };

    // Preserve strong-beat parity on beat alignment for both double-time and half-time folds.
    let in_beat = next
        .downbeat
        .filter(|_| pi > 1.5 * next.period)
        .map_or(next.first, |d| d.rem_euclid(pi));
    let (out_beat, out_step) =
        out.downbeat
            .filter(|_| bar_multiple > 1)
            .map_or((out.first, po), |bar| {
                let stride = bar_multiple as f64 * po;
                (bar.rem_euclid(stride), stride)
            });
    if let (Some(out_bar), Some(in_bar)) = (out.downbeat, next.downbeat) {
        if let Some(found) = fit(out_bar, BAR_BEATS * po, in_bar, true, &candidates) {
            return Some(found);
        }
        // Bar alignment can miss voices or room by a pickup or trailing bar, so retry short blends on the beat.
        let short: Vec<Layout> = candidates
            .iter()
            .copied()
            .filter(|l| l.lead + l.ramp + l.settle <= PHRASES[2])
            .collect();
        return fit(out_beat, out_step, in_beat, false, &short);
    }
    fit(out_beat, out_step, in_beat, false, &candidates)
}

/// Bar where bass trades: near the ramp's centre, snapped onto an interior incoming bar on half-time folds.
fn traded_bar(
    layout: Layout,
    bars: usize,
    as_is: bool,
    barred: bool,
    bar_multiple: usize,
) -> usize {
    let mid = if as_is {
        bars / 2
    } else {
        layout.lead + layout.ramp.div_ceil(2)
    }
    .max(1);
    if !barred || bar_multiple <= 1 || mid.is_multiple_of(bar_multiple) || bars <= bar_multiple {
        return mid;
    }
    let interior = 1..=(bars - 1);
    let ramp_end = (layout.lead + layout.ramp).min(bars - 1);
    let range = if as_is || layout.lead > ramp_end {
        interior.clone()
    } else {
        layout.lead.max(1)..=ramp_end
    };
    let snap = |within: RangeInclusive<usize>| {
        within
            .filter(|&b| b.is_multiple_of(bar_multiple))
            .min_by(|&a, &b| {
                a.abs_diff(mid)
                    .cmp(&b.abs_diff(mid))
                    .then_with(|| b.cmp(&a))
            })
    };
    snap(range).or_else(|| snap(interior)).unwrap_or(mid)
}

/// Ordered candidate bar layouts for a BPM gap, harmonic cap, detuning, and outro fade length.
pub(super) fn layouts(gap: f64, most: usize, detuned: bool, outro_bars: f64) -> Vec<Layout> {
    if detuned {
        let least = ((gap / SLOPE).ceil() as usize).max(1);
        let steep = ((gap / STEEP_SLOPE).ceil() as usize).max(1);
        let fade = outro_bars.ceil() as usize;
        let ramps: Vec<usize> = if steep < least {
            vec![least, steep]
        } else {
            vec![least]
        };
        let mut all = Vec::new();
        for &ramp in &ramps {
            if ramp + 2 > PHRASES[0] {
                continue;
            }
            let max_lead = fade
                .saturating_sub(ramp + 1)
                .max(1)
                .min(PHRASES[0] - ramp - 1);
            for lead in 1..=max_lead {
                all.push(Layout {
                    lead,
                    ramp,
                    settle: 1,
                });
            }
        }
        let rank = |l: &Layout| {
            let bars = l.lead + l.ramp + l.settle;
            if bars >= fade {
                (0i32, bars as isize, -(l.ramp as isize))
            } else {
                (1i32, -(bars as isize), -(l.ramp as isize))
            }
        };
        all.sort_by_key(rank);
        // Zero-lead layouts come last so tight voices or half-time bars still sync when longer ones cannot.
        let mut brief: Vec<Layout> = ramps
            .into_iter()
            .filter(|&ramp| ramp < PHRASES[0])
            .map(|ramp| Layout {
                lead: 0,
                ramp,
                settle: 1,
            })
            .collect();
        brief.sort_by_key(rank);
        all.extend(brief);
        return all;
    }

    let mut ends = Vec::with_capacity(LEAD_BARS + SETTLE_BARS - 1);
    for lead in (1..=LEAD_BARS).rev() {
        ends.push((lead, SETTLE_BARS));
    }
    for settle in (1..SETTLE_BARS).rev() {
        ends.push((1, settle));
    }
    let gentle = |bars: usize| -> Vec<Layout> {
        ends.iter()
            .filter_map(|&(lead, settle)| {
                let ramp = bars.checked_sub(lead + settle)?;
                (ramp >= 1 && gap <= SLOPE * ramp as f64).then_some(Layout { lead, ramp, settle })
            })
            .collect()
    };
    let phrase = |bars: usize| -> Vec<Layout> {
        let found = gentle(bars);
        let ramp = bars.saturating_sub(2);
        if found.is_empty() && ramp >= 1 && gap <= STEEP_SLOPE * ramp as f64 {
            vec![Layout {
                lead: 1,
                ramp,
                settle: 1,
            }]
        } else {
            found
        }
    };

    let top = if gentle(PHRASES[1]).is_empty() {
        PHRASES[0]
    } else {
        PHRASES[1]
    };
    let cap = top.min(most);
    let mut within: Vec<Layout> = PHRASES
        .into_iter()
        .filter(|&p| p <= cap)
        .flat_map(phrase)
        .collect();
    if !within.is_empty() {
        // A 2-bar bar-synced blend when longer phrases don't fit room or voices.
        if gap <= STEEP_SLOPE {
            within.push(Layout {
                lead: 0,
                ramp: 1,
                settle: 1,
            });
        }
        return within;
    }
    [PHRASES[2], PHRASES[1]]
        .into_iter()
        .filter(|&p| p > most)
        .map(phrase)
        .find(|v| !v.is_empty())
        .unwrap_or_default()
}

fn trade_unsynced(intro: &Analysis, len: f64, rate: f64) -> (usize, usize) {
    let (trade_len, trade_end) =
        intro
            .beats
            .map_or((TRADE_SECS * rate, (len + TRADE_SECS * rate) / 2.0), |b| {
                let (first, step) = b
                    .downbeat
                    .map_or((b.first, b.period), |d| (d, BAR_BEATS * b.period));
                let k = ((len / 2.0 - first) / step).round().max(0.0);
                (b.period / 2.0, first + k * step)
            });
    trade_ending(trade_end, trade_len, len)
}

fn trade_ending(end: f64, length: f64, frames: f64) -> (usize, usize) {
    let safe_frames = if frames.is_finite() {
        frames.max(0.0)
    } else {
        0.0
    };
    let safe_length = if length.is_finite() {
        length.clamp(0.0, safe_frames)
    } else {
        0.0
    };
    let safe_end = if end.is_finite() {
        end
    } else {
        safe_frames / 2.0
    };
    (
        (safe_end - safe_length).clamp(0.0, safe_frames - safe_length) as usize,
        (safe_length as usize).max(1),
    )
}

fn half(frames: f64, seconds: f64, rate: f64) -> f64 {
    if frames < seconds * rate {
        frames / 2.0
    } else {
        f64::INFINITY
    }
}

/// Folds `period` by octaves to the nearest octave of `to` on a log scale (`sqrt(2)` boundary).
pub(super) fn fold(mut period: f64, to: f64) -> f64 {
    if !period.is_finite() || !to.is_finite() || period <= 0.0 || to <= 0.0 {
        return period;
    }
    let high = to * SQRT_2;
    let low = to / SQRT_2;
    while period > high {
        period /= 2.0;
    }
    while period < low && period <= f64::MAX / 2.0 {
        period *= 2.0;
    }
    period
}

pub(super) fn equal_power(t: f32) -> (f32, f32) {
    let (rise, fall) = (t.clamp(0.0, 1.0) * FRAC_PI_2).sin_cos();
    (rise, fall.max(0.0))
}

/// A plain fade's (rise, fall) at `t` along `curve`.
fn faded(curve: FadeCurve, t: f32) -> (f32, f32) {
    match curve {
        FadeCurve::EqualPower => equal_power(t),
        FadeCurve::Linear => {
            let t = t.clamp(0.0, 1.0);
            (t, 1.0 - t)
        }
        FadeCurve::Smooth => {
            let s = ease(t);
            (s, 1.0 - s)
        }
    }
}

#[inline(always)]
fn ease(s: f32) -> f32 {
    let s = s.clamp(0.0, 1.0);
    s * s * (3.0 - 2.0 * s)
}

/// Blends a high-passed signal back to exact dry over the final `DRY_TAIL` of its opening.
#[inline(always)]
fn blend_dry_tail(filtered: [f32; 2], dry: [f32; 2], progress: f32) -> [f32; 2] {
    if progress <= 1.0 - DRY_TAIL {
        return filtered;
    }
    let blend = ease((progress - (1.0 - DRY_TAIL)) / DRY_TAIL);
    [
        filtered[0] + (dry[0] - filtered[0]) * blend,
        filtered[1] + (dry[1] - filtered[1]) * blend,
    ]
}

/// Divides a deck's fade back out of its lows so bass stays whole on the carrying deck.
#[inline(always)]
fn lift(fade: f32) -> f32 {
    if fade <= 0.0 {
        MAX_BASS_LIFT
    } else {
        (1.0 / fade).min(MAX_BASS_LIFT)
    }
}

#[inline(always)]
fn read_pair(frame: &[f32]) -> [f32; 2] {
    match frame {
        [l, r, ..] => [*l, *r],
        [m] => [*m, 0.0],
        [] => [0.0, 0.0],
    }
}

#[inline(always)]
fn write_pair(frame: &mut [f32], pair: [f32; 2]) {
    match frame {
        [l, r, ..] => {
            *l = pair[0];
            *r = pair[1];
        }
        [m] => *m = pair[0],
        [] => {}
    }
}

fn open_hz(rate: u32) -> f64 {
    OPEN_HZ.min(0.45 * f64::from(rate))
}

/// Mixes a blend in its planned style for mono or stereo interleaved buffers.
pub(super) struct Mixer {
    step: f32,
    mixed: usize,
    channels: usize,
    style: Styled,
}

enum Styled {
    Plain(FadeCurve),
    Trade(Trade),
    Sweep(Sweep),
    Echo(Echo),
}

impl Mixer {
    pub(super) fn new(frames: usize, style: Style, rate: u32, channels: usize) -> Self {
        let rate_f64 = f64::from(rate);
        let style = match style {
            Style::Blend { trade: None } => Styled::Plain(FadeCurve::EqualPower),
            Style::Fade(curve) => Styled::Plain(curve),
            Style::Blend {
                trade: Some((at, len)),
            } => Styled::Trade(Trade {
                frames,
                at,
                len,
                incoming_bass: Filter4::new(f64::from(BASS_HZ), rate_f64),
                outgoing_filter: Filter4::new(f64::from(BASS_HZ), rate_f64),
                in_shelf: (0.0, 0.0),
                out_shelf: (0.0, 0.0),
                r0: 0.0,
                f0: 1.0,
                dr: 0.0,
                df: 0.0,
                exact_fade: false,
            }),
            Style::Sweep { skew } => {
                let sweep_open_hz = open_hz(rate);
                let edge = (EDGE_SECS * rate as f32).max(1.0);
                let entry = edge.min(frames as f32 * DRY_TAIL);
                Styled::Sweep(Sweep {
                    skew,
                    rate,
                    sweep_open_hz,
                    sweep_low_log_ratio: (SWEEP_TO_HZ / sweep_open_hz).ln(),
                    sweep_high_log_ratio: (OPENED_HZ / SWEEP_FROM_HZ).ln(),
                    entry,
                    inv_entry: 1.0 / entry.max(1.0),
                    outgoing_filter: Filter4::new(sweep_open_hz, rate_f64),
                    incoming_sweep: SweepHigh::new(SWEEP_FROM_HZ, rate_f64),
                })
            }
            Style::Echo { beat } => {
                let beat = beat.max(1);
                Styled::Echo(Echo {
                    frames,
                    beat,
                    rate,
                    line: Vec::new(),
                    incoming_bass: Filter4::new(f64::from(BASS_HZ), rate_f64),
                    damp_low: Lows::new(ECHO_LOW_HZ, rate),
                    damp_high: Lows::new(ECHO_HIGH_HZ, rate),
                    edge: (EDGE_SECS * rate as f32).max(1.0),
                })
            }
        };
        Self {
            step: 1.0 / frames.max(1) as f32,
            mixed: 0,
            channels,
            style,
        }
    }

    pub(super) fn mix(&mut self, new: &mut [f32], old: &[f32], old_gain: f32) {
        if self.channels == 0 {
            return;
        }
        let first = self.mixed;
        let count = (new.len() / self.channels).min(old.len() / self.channels);
        self.mixed += count;
        let step = self.step;
        match &mut self.style {
            Styled::Plain(curve) => {
                for ((new_f, old_f), frame) in new
                    .chunks_exact_mut(self.channels)
                    .zip(old.chunks_exact(self.channels))
                    .zip(first..)
                {
                    let (fade_in, fade_out) = faded(*curve, frame as f32 * step);
                    let fade_out = fade_out * old_gain;
                    for (sample, &old) in new_f.iter_mut().zip(old_f) {
                        *sample = *sample * fade_in + old * fade_out;
                    }
                }
            }
            Styled::Trade(trade) => trade.mix(new, old, self.channels, first, step, old_gain),
            Styled::Sweep(sweep) => sweep.mix(new, old, self.channels, first, step, old_gain),
            Styled::Echo(echo) => echo.mix(new, old, self.channels, first, old_gain),
        }
    }
}

struct Trade {
    frames: usize,
    at: usize,
    len: usize,
    incoming_bass: Filter4,
    outgoing_filter: Filter4,
    in_shelf: (f64, f64),
    out_shelf: (f64, f64),
    r0: f32,
    f0: f32,
    dr: f32,
    df: f32,
    exact_fade: bool,
}

impl Trade {
    /// Equal-power fade with a 160 Hz 24 dB/oct low-shelf trade keeping bass whole on the carrying deck.
    fn mix(
        &mut self,
        new: &mut [f32],
        old: &[f32],
        channels: usize,
        first: usize,
        step: f32,
        old_gain: f32,
    ) {
        let len = self.len.max(1);
        let inv_len = 1.0 / len as f32;
        let inv_retune = 1.0 / RETUNE_FRAMES as f32;
        let end = self.at + len;
        for ((new_f, old_f), frame) in new
            .chunks_exact_mut(channels)
            .zip(old.chunks_exact(channels))
            .zip(first..)
        {
            if frame.is_multiple_of(RETUNE_FRAMES) {
                let (r0, f0) = equal_power(frame as f32 * step);
                self.r0 = r0;
                self.f0 = f0;
                if frame + RETUNE_FRAMES <= self.frames {
                    let (r1, f1) = equal_power((frame + RETUNE_FRAMES) as f32 * step);
                    self.dr = (r1 - r0) * inv_retune;
                    self.df = (f1 - f0) * inv_retune;
                    self.exact_fade = false;
                } else {
                    self.exact_fade = true;
                }
                if frame < self.at {
                    self.in_shelf = (0.0, 0.0);
                    self.out_shelf = Filter4::shelf_gains(f64::from(lift(f0)));
                } else if frame < end {
                    // Linear swap so in-phase kicks still sum to one right through the trade.
                    let s = ease((frame - self.at) as f32 * inv_len);
                    self.in_shelf = Filter4::shelf_gains(f64::from(s * lift(r0)));
                    self.out_shelf = Filter4::shelf_gains(f64::from((1.0 - s) * lift(f0)));
                } else {
                    self.in_shelf = Filter4::shelf_gains(f64::from(lift(r0)));
                    self.out_shelf = (0.0, 0.0);
                }
            }
            let (rise, fall) = if self.exact_fade {
                equal_power(frame as f32 * step)
            } else {
                let sub = (frame & (RETUNE_FRAMES - 1)) as f32;
                (self.r0 + self.dr * sub, self.f0 + self.df * sub)
            };
            let mut new_p = read_pair(new_f);
            let mut old_p = read_pair(old_f);
            new_p = self
                .incoming_bass
                .shelf_with(new_p, self.in_shelf.0, self.in_shelf.1);
            old_p = self
                .outgoing_filter
                .shelf_with(old_p, self.out_shelf.0, self.out_shelf.1);
            let out_gain = fall * old_gain;
            write_pair(
                new_f,
                [
                    new_p[0] * rise + old_p[0] * out_gain,
                    new_p[1] * rise + old_p[1] * out_gain,
                ],
            );
        }
    }
}

struct Sweep {
    skew: bool,
    rate: u32,
    sweep_open_hz: f64,
    sweep_low_log_ratio: f64,
    sweep_high_log_ratio: f64,
    entry: f32,
    inv_entry: f32,
    outgoing_filter: Filter4,
    incoming_sweep: SweepHigh,
}

impl Sweep {
    /// Sweeps outgoing low-pass down as incoming high-pass opens; skewed sweeps shift onto the overlap.
    fn mix(
        &mut self,
        new: &mut [f32],
        old: &[f32],
        channels: usize,
        first: usize,
        step: f32,
        old_gain: f32,
    ) {
        let rate_f64 = f64::from(self.rate);
        let in_start = if self.skew { 1.0 - SKEW } else { 0.0 };
        let in_span = if self.skew { SKEW * OPEN_BY } else { OPEN_BY };
        let in_end = in_start + in_span;
        let inv_in_span = 1.0 / in_span;
        let inv_skew = 1.0 / SKEW;
        let inv_overlap = 1.0 / (2.0 * SKEW - 1.0);
        for ((new_f, old_f), frame) in new
            .chunks_exact_mut(channels)
            .zip(old.chunks_exact(channels))
            .zip(first..)
        {
            let t = frame as f32 * step;
            let opening = t >= in_start && t < in_end;
            let fading = !self.skew || t < SKEW;
            if frame.is_multiple_of(RETUNE_FRAMES) {
                if fading {
                    let out_progress = if self.skew {
                        (t * inv_skew).min(1.0)
                    } else {
                        t
                    };
                    self.outgoing_filter.tune(
                        self.sweep_open_hz
                            * (self.sweep_low_log_ratio * f64::from(out_progress)).exp(),
                        rate_f64,
                    );
                }
                if opening {
                    let u = (t - in_start) * inv_in_span;
                    self.incoming_sweep.tune(
                        SWEEP_FROM_HZ * (self.sweep_high_log_ratio * f64::from(u)).exp(),
                        rate_f64,
                    );
                }
            }
            let (rise, fall) = if !self.skew {
                equal_power(t)
            } else if t <= 1.0 - SKEW {
                (0.0, 1.0)
            } else if t >= SKEW {
                (1.0, 0.0)
            } else {
                equal_power((t - (1.0 - SKEW)) * inv_overlap)
            };
            let heard = if t < in_start {
                [0.0, 0.0]
            } else if opening {
                let new_p = read_pair(new_f);
                let u = (t - in_start) * inv_in_span;
                let shaped = blend_dry_tail(self.incoming_sweep.run(new_p), new_p, u);
                [shaped[0] * rise, shaped[1] * rise]
            } else {
                let new_p = read_pair(new_f);
                [new_p[0] * rise, new_p[1] * rise]
            };
            let fading_out = if fading {
                let old_p = read_pair(old_f);
                let low = self.outgoing_filter.low(old_p);
                // Crossfade in from dry while the cold low-pass warms up so frame 0 never clicks.
                let shaped = if (frame as f32) < self.entry {
                    let b = ease(frame as f32 * self.inv_entry);
                    [
                        old_p[0] + (low[0] - old_p[0]) * b,
                        old_p[1] + (low[1] - old_p[1]) * b,
                    ]
                } else {
                    low
                };
                let out_gain = fall * old_gain;
                [shaped[0] * out_gain, shaped[1] * out_gain]
            } else {
                [0.0, 0.0]
            };
            write_pair(new_f, [heard[0] + fading_out[0], heard[1] + fading_out[1]]);
        }
    }
}

struct Echo {
    frames: usize,
    beat: usize,
    rate: u32,
    line: Vec<f32>,
    incoming_bass: Filter4,
    damp_low: Lows,
    damp_high: Lows,
    edge: f32,
}

impl Echo {
    /// Plays beat 1 dry while ducking incoming bass, then crossfades smoothly into damped repeats.
    fn mix(&mut self, new: &mut [f32], old: &[f32], channels: usize, first: usize, old_gain: f32) {
        // Lazily allocate the delay line on first mix so replanned blends hold zero bytes.
        if self.line.is_empty() {
            self.line = vec![0.0; self.beat * channels];
        }
        let (len, beat, edge) = (self.frames, self.beat, self.edge);
        let inv_beat = 1.0 / beat as f32;
        let inv_edge = 1.0 / edge;
        let open_start = beat.saturating_sub(edge as usize);
        let open_length = (beat / 4)
            .min((0.15 * f64::from(self.rate)) as usize)
            .max(1);
        let open_end = (open_start + open_length).min(len);
        let inv_open = 1.0 / open_end.saturating_sub(open_start).max(1) as f32;
        let line_len = self.line.len();
        let mut cursor = (first % beat) * channels;
        for ((new_f, old_f), frame) in new
            .chunks_exact_mut(channels)
            .zip(old.chunks_exact(channels))
            .zip(first..)
        {
            let (fade_in, dry, send) = if frame < beat {
                let fade_in = ((frame as f32 * inv_beat).clamp(0.0, 1.0) * FRAC_PI_2).sin();
                (fade_in, 1.0, ease((frame + 1) as f32 * inv_edge))
            } else if ((frame - beat) as f32) < edge {
                // Seam fades out while feeding a feedback-scaled tail into the repeat's start.
                let dry = ease(1.0 - (frame - beat) as f32 * inv_edge);
                (1.0, dry, dry * FEEDBACK)
            } else {
                (1.0, 0.0, 0.0)
            };
            let mut new_p = read_pair(new_f);
            if frame < open_start {
                new_p = self.incoming_bass.shelf(new_p, 0.0);
            } else if frame < open_end {
                let s = ease((frame - open_start) as f32 * inv_open);
                new_p = self
                    .incoming_bass
                    .shelf(new_p, f64::from((s * FRAC_PI_2).sin()));
            }
            let old_p = read_pair(old_f);
            let left = len.saturating_sub(frame);
            let ring = FEEDBACK
                * if left < beat {
                    (left as f32 * inv_beat * FRAC_PI_2).sin()
                } else {
                    1.0
                };
            let echoed = read_pair(&self.line[cursor..cursor + channels]);
            let fed = self.damp_low.run([
                old_p[0] * send + echoed[0] * FEEDBACK,
                old_p[1] * send + echoed[1] * FEEDBACK,
            ]);
            let damp_hi = self.damp_high.run(fed);
            let next_echo = [fed[0] - damp_hi[0], fed[1] - damp_hi[1]];
            write_pair(&mut self.line[cursor..cursor + channels], next_echo);
            cursor += channels;
            if cursor == line_len {
                cursor = 0;
            }
            write_pair(
                new_f,
                [
                    new_p[0] * fade_in + (old_p[0] * dry + echoed[0] * ring) * old_gain,
                    new_p[1] * fade_in + (old_p[1] * dry + echoed[1] * ring) * old_gain,
                ],
            );
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::audio::engine::tone::tests::{flat_tone, key_tone};
    use std::path::PathBuf;

    const RATE: u32 = 48_000;

    pub(in crate::audio::engine) fn mix_files() -> Vec<PathBuf> {
        let dir = std::env::var_os("LILY_MIX_DIR").map_or_else(
            || crate::settings::data_dir().join("downloads"),
            PathBuf::from,
        );
        let audio = ["webm", "m4a", "mp4", "opus", "ogg", "mp3", "flac", "wav"];
        let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| Some(e.ok()?.path()))
            .filter(|p| {
                p.extension()
                    .is_some_and(|e| audio.iter().any(|a| e.eq_ignore_ascii_case(a)))
            })
            .collect();
        files.sort();
        assert!(!files.is_empty(), "no audio in {}", dir.display());
        files
    }

    pub(in crate::audio::engine) fn white(seed: u32) -> impl FnMut() -> f32 {
        let mut seed = seed;
        move || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) as f32 / (1 << 24) as f32 - 0.5
        }
    }

    fn clicks(bpm: f64, offset: f64, secs: f64) -> Vec<f32> {
        let frames = (secs * f64::from(RATE)) as usize;
        let period = 60.0 / bpm * f64::from(RATE);
        let mut samples = vec![0.0; frames * 2];
        let mut at = offset * f64::from(RATE);
        while (at as usize) < frames {
            let start = at as usize;
            for frame in start..(start + 240).min(frames) {
                samples[frame * 2] = 0.8;
                samples[frame * 2 + 1] = 0.8;
            }
            at += period;
        }
        samples
    }

    fn stereo(secs: f64, mut at: impl FnMut(usize) -> f32) -> Vec<f32> {
        (0..(secs * f64::from(RATE)) as usize * 2)
            .map(|i| at(i / 2))
            .collect()
    }

    fn noise(secs: f64, gain: impl Fn(f64) -> f32) -> Vec<f32> {
        let mut x = white(1);
        stereo(secs, |frame| x() * gain(frame as f64 / f64::from(RATE)))
    }

    fn shaped(samples: &[f32], gain: impl Fn(f64) -> f32) -> Vec<f32> {
        let at = |i: usize| (i / 2) as f64 / f64::from(RATE);
        samples
            .iter()
            .enumerate()
            .map(|(i, s)| s * gain(at(i)))
            .collect()
    }

    fn secs(frames: f64) -> f64 {
        frames / f64::from(RATE)
    }

    fn tempo(beats: Beats) -> f64 {
        60.0 / secs(beats.period)
    }

    fn analysed_with(
        samples: &[f32],
        seed: Option<Beats>,
        voice: Option<Voice>,
        tone: Option<Tone>,
    ) -> Analysis {
        let frames = samples.len() / 2;
        let mut meter = Meter::new(RATE, frames, 1.0);
        meter.add(samples, 2);
        meter.analysis(frames, seed, voice, tone)
    }

    fn analysed(samples: &[f32]) -> Analysis {
        analysed_with(samples, None, None, None)
    }

    fn plan_v(tail: &Analysis, intro: &Analysis, voices: Voices) -> Mix {
        super::plan(tail, intro, f64::from(RATE), usize::MAX, voices, true)
    }

    fn plan(tail: &Analysis, intro: &Analysis) -> Mix {
        plan_v(tail, intro, Voices::default())
    }

    fn synced_v(tail: &Analysis, intro: &Analysis, voices: Voices) -> Option<Synced> {
        let heard = harmony(
            tail.tone.as_ref().and_then(Tone::key),
            intro.tone.as_ref().and_then(Tone::key),
        );
        super::synced(
            tail,
            intro,
            f64::from(RATE),
            usize::MAX,
            voices,
            heard,
            true,
        )
    }

    fn synced(tail: &Analysis, intro: &Analysis) -> Option<Synced> {
        synced_v(tail, intro, Voices::default())
    }

    fn sizes(l: Layout) -> [usize; 3] {
        [l.lead, l.ramp, l.settle]
    }

    fn bars_run(s: &Synced) -> usize {
        s.layout.lead + s.layout.ramp + s.layout.settle
    }

    fn blend_secs(tail: &[f32]) -> f64 {
        let intro = analysed(&noise(12.0, |_| 1.0));
        secs(plan(&analysed(tail), &intro).frames as f64)
    }

    fn off_grid(at: f64, from: f64, every: f64) -> f64 {
        let phase = (at - from).rem_euclid(every);
        phase.min(every - phase)
    }

    fn fade_out_gain(t: f64) -> f32 {
        10f32.powf(-2.0 * ((t - 10.0).max(0.0) / 10.0) as f32)
    }

    fn late_fade(t: f64) -> f32 {
        10f32.powf(-2.0 * ((t - 24.0).max(0.0) / 10.0) as f32)
    }

    fn bars(t: f64) -> f32 {
        if ((t / 2.5) as u32).is_multiple_of(2) {
            1.0
        } else {
            0.25
        }
    }

    fn voices(last: f64, first: f64) -> Voices {
        let rate = f64::from(RATE);
        Voices {
            last: Some(last * rate),
            first: Some(first * rate),
            timed: true,
        }
    }

    fn steady_beats(bpm: f64, bars: bool) -> Beats {
        let first = 0.13 * f64::from(RATE);
        Beats {
            period: 60.0 / bpm * f64::from(RATE),
            first,
            downbeat: bars.then_some(first),
        }
    }

    fn bass(hz: f32, secs: f64, gain: f32) -> Vec<f32> {
        stereo(secs, |frame| {
            gain * (TAU * hz * frame as f32 / RATE as f32).sin()
        })
    }

    fn saw(hz: f32, secs: f64, gain: f32) -> Vec<f32> {
        stereo(secs, |frame| {
            gain * (2.0 * (hz * frame as f32 / RATE as f32).fract() - 1.0)
        })
    }

    fn kicks(bpm: f64, secs: f64, gain: impl Fn(usize) -> f32) -> Vec<f32> {
        let period = 60.0 / bpm;
        stereo(secs, |frame| {
            let t = frame as f64 / f64::from(RATE) - 0.13;
            let since = t.rem_euclid(period) as f32;
            if t < 0.0 {
                0.0
            } else {
                gain((t / period) as usize) * (-since / 0.05).exp() * (TAU * 60.0 * since).sin()
            }
        })
    }

    fn mixed(parts: &[Vec<f32>]) -> Vec<f32> {
        (0..parts[0].len())
            .map(|i| parts.iter().map(|p| p[i]).sum())
            .collect()
    }

    fn gated(samples: &[f32], secs: std::ops::Range<f64>) -> Vec<f32> {
        shaped(samples, |t| if secs.contains(&t) { 1.0 } else { 0.0 })
    }

    fn taps(bpm: f64, per_beat: f64, secs: f64, gain: impl Fn(usize) -> f32) -> Vec<f32> {
        let step = 60.0 / bpm / per_beat;
        let mut x = white(7);
        stereo(secs, |frame| {
            let x = x();
            let t = frame as f64 / f64::from(RATE) - 0.13;
            if t < 0.0 {
                return 0.0;
            }
            gain((t / step) as usize) * (-(t.rem_euclid(step) as f32) / 0.03).exp() * x
        })
    }

    fn accented(bpm: f64, secs: f64, phase: usize) -> Vec<f32> {
        let gain = |k: usize| if k % 4 == phase { 0.6 } else { 0.25 };
        mixed(&[kicks(bpm, secs, gain), noise(secs, |_| 0.05)])
    }

    fn seeded_pair(
        out: f64,
        next: f64,
        tones: (Option<Tone>, Option<Tone>),
    ) -> (Analysis, Analysis) {
        let loud_tail = noise(34.0, |_| 1.0);
        let loud_intro = noise(30.0, |_| 1.0);
        (
            analysed_with(&loud_tail, Some(steady_beats(out, true)), None, tones.0),
            analysed_with(&loud_intro, Some(steady_beats(next, true)), None, tones.1),
        )
    }

    fn kicked_pair(
        out: f64,
        next: f64,
        tones: (Option<Tone>, Option<Tone>),
    ) -> (Analysis, Analysis) {
        (
            analysed_with(&accented(out, 34.0, 1), None, None, tones.0),
            analysed_with(&accented(next, 30.0, 0), None, None, tones.1),
        )
    }

    fn on_the_beat(beats: Option<Beats>, bpm: f64) -> bool {
        beats.is_some_and(|b| {
            (fold(tempo(b), bpm) - bpm).abs() / bpm < 0.003
                && off_grid(secs(b.first), 0.13, 60.0 / bpm) < 0.012
        })
    }

    fn logits(peaks: &[usize]) -> Vec<f32> {
        let mut out = vec![-5.0f32; BeatMel::WINDOW_FRAMES];
        for &p in peaks {
            out[p] = 4.0;
            if p > 0 {
                out[p - 1] = out[p - 1].max(1.0);
            }
            if p + 1 < out.len() {
                out[p + 1] = out[p + 1].max(1.0);
            }
        }
        out
    }

    fn beat_frames(
        every: usize,
        from: usize,
        numbers: impl IntoIterator<Item = usize>,
        missing: &[usize],
    ) -> Vec<usize> {
        numbers
            .into_iter()
            .filter(|n| !missing.contains(n))
            .map(|n| from + n * every)
            .collect()
    }

    fn whole_seed(s: Option<Seed>) -> Option<Beats> {
        s?.beats(1.0, 0.0, 30)
    }

    // --- TempoClock & layouts tests ---

    #[test]
    fn counts_the_clock_both_ways_and_follows_on_both_decks() {
        let rate = f64::from(RATE);
        for bpm in [96.0, 117.0, 120.0, 124.0, 150.0] {
            let clock = TempoClock {
                first: -0.3,
                out_period: 24_000.0,
                in_period: 60.0 / bpm * rate,
                ramp_from: 16.0,
                ramp_to: 24.0,
                end: 32.0,
            };
            let counted = |frames: f64| {
                let width = frames / 20_000.0;
                (0..20_000).fold(clock.first, |acc, i| {
                    acc + width / clock.period_at((i as f64 + 0.5) * width)
                })
            };
            assert!((counted(clock.frame_at(clock.ramp_to)) - clock.ramp_to).abs() < 1e-6);
            assert!((counted(clock.frames()) - clock.end).abs() < 1e-6);
            for b in [clock.ramp_from, clock.ramp_to] {
                assert!((clock.frame_at(b.next_down()) - clock.frame_at(b.next_up())).abs() < 1e-6);
            }
            for f in [clock.ramp_start(), clock.ramp_end()] {
                assert!(
                    (clock.period_at(f.next_down()) - clock.period_at(f.next_up())).abs() < 1e-6
                );
            }
            let h = 1e-3;
            let mut b = 0.0;
            while b <= clock.end {
                let slope = (clock.frame_at(b + h) - clock.frame_at(b - h)) / (2.0 * h);
                assert!((slope / clock.period_at(clock.frame_at(b)) - 1.0).abs() < 1e-5);
                b += 0.5;
            }

            let decks = clock.decks().unwrap();
            for beat in 0..=clock.end as usize {
                let b = beat as f64;
                let frame = clock.frame_at(b);
                assert!(
                    (decks.outgoing.song_frames(frame) - clock.out_period * (b - clock.first))
                        .abs()
                        < 1e-6
                );
                assert!(
                    (decks.incoming.song_frames(frame) - clock.in_period * (b - clock.first)).abs()
                        < 1e-6
                );
            }
            let mut frame = 0.0;
            while frame < clock.ramp_start() {
                assert_eq!(decks.outgoing.song_frames(frame), frame);
                frame += 1_001.0;
            }
            assert_eq!(
                decks.outgoing.song_frames(clock.ramp_start()),
                clock.ramp_start()
            );
            let ahead = decks.incoming.song_frames(clock.ramp_end()) - clock.ramp_end();
            for f in [
                clock.ramp_end() + 1.0,
                clock.ramp_end() + rate,
                clock.frames(),
            ] {
                assert!((decks.incoming.song_frames(f) - f - ahead).abs() < 1e-6);
            }
            assert_eq!(
                decks.incoming.song_frames(1.0) - decks.incoming.song_frames(0.0),
                clock.in_period / clock.out_period
            );
        }
    }

    #[test]
    fn ramps_from_zero_lead_with_or_without_pickup() {
        let rate = f64::from(RATE);
        for first in [0.0, -0.3] {
            for bpm in [96.0, 117.0, 120.0, 124.0, 150.0] {
                let clock = TempoClock {
                    first,
                    out_period: 24_000.0,
                    in_period: 60.0 / bpm * rate,
                    ramp_from: 0.0,
                    ramp_to: 4.0,
                    end: 8.0,
                };
                let decks = clock.decks().unwrap();
                for beat in 0..=clock.end as usize {
                    let b = beat as f64;
                    let frame = clock.frame_at(b);
                    assert!(
                        (decks.outgoing.song_frames(frame) - clock.out_period * (b - first)).abs()
                            < 1e-6,
                        "{first}, {bpm} at {beat}"
                    );
                    assert!(
                        (decks.incoming.song_frames(frame) - clock.in_period * (b - first)).abs()
                            < 1e-6,
                        "{first}, {bpm} at {beat}"
                    );
                }
                let ahead = decks.incoming.song_frames(clock.ramp_end()) - clock.ramp_end();
                assert!(
                    (decks.incoming.song_frames(clock.frames()) - clock.frames() - ahead).abs()
                        < 1e-6,
                    "{first}, {bpm}"
                );
            }
            // A zero-length ramp is refused rather than building a degenerate stretch.
            let degenerate = TempoClock {
                first,
                out_period: 24_000.0,
                in_period: 24_000.0,
                ramp_from: 0.0,
                ramp_to: 0.0,
                end: 4.0,
            };
            assert!(degenerate.decks().is_none());
        }
    }

    #[test]
    fn orders_layouts() {
        let ls = |gap: f64, most: usize, detuned: bool, outro: f64| -> Vec<[usize; 3]> {
            layouts(gap, most, detuned, outro)
                .into_iter()
                .map(sizes)
                .collect()
        };
        assert_eq!(
            ls(1.6, 16, false, 0.0),
            vec![
                [4, 2, 2],
                [3, 3, 2],
                [2, 4, 2],
                [1, 5, 2],
                [1, 6, 1],
                [1, 1, 2],
                [1, 2, 1],
                [0, 1, 1]
            ]
        );
        assert_eq!(ls(5.0, 16, false, 0.0).last(), Some(&[0, 1, 1]));
        assert_ne!(ls(5.1, 16, false, 0.0).last(), Some(&[0, 1, 1]));
        assert_eq!(
            ls(15.5, 16, false, 0.0),
            vec![
                [4, 10, 2],
                [3, 11, 2],
                [2, 12, 2],
                [1, 13, 2],
                [1, 14, 1],
                [1, 6, 1]
            ]
        );
        assert_eq!(
            ls(7.0, 16, false, 0.0),
            vec![[3, 3, 2], [2, 4, 2], [1, 5, 2], [1, 6, 1], [1, 2, 1]]
        );
        assert_eq!(ls(7.8, 4, false, 0.0), vec![[1, 2, 1]]);
        assert_eq!(ls(10.0, 4, false, 0.0), vec![[1, 2, 1]]);
        assert_eq!(ls(10.1, 4, false, 0.0), vec![[1, 5, 2], [1, 6, 1]]);
        assert_eq!(ls(15.4, 4, false, 0.0), vec![[1, 6, 1]]);
        assert_eq!(ls(30.0, 4, false, 0.0), vec![[1, 6, 1]]);
        assert!(ls(30.1, 4, false, 0.0).is_empty());
        assert_eq!(ls(45.0, 16, true, 0.0), vec![[1, 9, 1], [0, 9, 1]]);
        assert_eq!(ls(1.6, 16, true, 0.0), vec![[1, 1, 1], [0, 1, 1]]);
        assert_eq!(
            ls(1.6, 16, true, 6.0),
            vec![[4, 1, 1], [3, 1, 1], [2, 1, 1], [1, 1, 1], [0, 1, 1]]
        );
        assert_eq!(
            ls(7.8, 4, true, 0.0),
            vec![[1, 2, 1], [1, 4, 1], [0, 2, 1], [0, 4, 1]]
        );
        assert_eq!(
            ls(7.8, 4, true, 7.5),
            vec![
                [3, 4, 1],
                [5, 2, 1],
                [2, 4, 1],
                [4, 2, 1],
                [1, 4, 1],
                [3, 2, 1],
                [2, 2, 1],
                [1, 2, 1],
                [0, 4, 1],
                [0, 2, 1]
            ]
        );
    }

    // --- Seed & Phased tests ---

    #[test]
    fn picks_the_models_peaks_as_beat_this_does() {
        let mut l = vec![-5.0f32; 40];
        l[9..=11].copy_from_slice(&[1.0, 3.0, 2.0]);
        l[19..=22].copy_from_slice(&[0.0, 2.0, 2.0, 0.0]);
        l[30] = -1.0;
        l[34] = 3.0;
        l[36] = 2.0;
        let found = peaks(&l);
        let want = [10.0 + 1.0 / 6.0, 20.5, 34.0];
        assert_eq!(found.len(), want.len());
        for (a, b) in found.iter().zip(want) {
            assert!((a - b).abs() < 1e-9, "{found:?}");
        }
        l[33] = f32::NEG_INFINITY;
        assert_eq!(peaks(&l).last().copied(), Some(34.0));

        // Wider equal-max plateaus merge into one peak at their midpoint.
        let mut wide = vec![-5.0f32; 20];
        wide[5..=7].copy_from_slice(&[2.0, 2.0, 2.0]);
        wide[14..=17].copy_from_slice(&[1.5, 1.5, 1.5, 1.5]);
        assert_eq!(peaks(&wide), [6.0, 15.5]);
    }

    #[test]
    fn seeds_a_grid_from_steady_beats_bars_and_missed_beats() {
        let mut bf = beat_frames(25, 7, 0..60, &[11]);
        bf.push(772);
        bf.sort_unstable();
        let mut db: Vec<usize> = (2..60).step_by(4).collect();
        db.push(5);
        let downs = beat_frames(25, 7, db, &[]);
        let s = seed(&logits(&bf), &logits(&downs)).unwrap();
        let g = whole_seed(Some(s.clone())).unwrap();
        assert!((g.period - 0.5).abs() < 1e-9 && (g.first - 0.14).abs() < 1e-9);
        assert!(!s.times.contains(&(772.0 / 50.0)));
        assert!((g.downbeat.unwrap() - 1.14).abs() < 1e-9);
        assert!(s.beats(1.0, 0.0, 3).is_some() && s.beats(1.0, 0.0, 2).is_none());

        // Downbeat before first beat.
        let late = beat_frames(25, 7, 1..60, &[]);
        let mut early_nums = vec![0usize];
        early_nums.extend((3..60).step_by(4));
        let early = beat_frames(25, 7, early_nums, &[]);
        let numbered = whole_seed(seed(&logits(&late), &logits(&early))).unwrap();
        assert!((numbered.downbeat.unwrap() - 1.64).abs() < 1e-9);

        // Stretches of missed beats.
        let missing: Vec<usize> = (11..=39).step_by(2).collect();
        let bf = beat_frames(25, 7, 0..60, &missing);
        let downs = beat_frames(25, 7, (3..60).step_by(4), &[]);
        let g = whole_seed(seed(&logits(&bf), &logits(&downs))).unwrap();
        assert!((g.period - 0.5).abs() < 1e-9 && (g.first - 0.14).abs() < 1e-9);
        assert!((g.downbeat.unwrap() - 1.64).abs() < 1e-9);

        // Stray peaks around missed beats.
        let missing2: Vec<usize> = (5..=25).step_by(2).collect();
        let mut strays = beat_frames(25, 7, 0..60, &missing2);
        strays.extend([270, 294]);
        strays.sort_unstable();
        let past = seed(&logits(&strays), &logits(&[])).unwrap();
        let pg = whole_seed(Some(past.clone())).unwrap();
        assert!((pg.period - 0.5).abs() < 1e-9 && !past.times.contains(&5.4));

        // Sparse 60 BPM doubled to 120 BPM.
        let missing3: Vec<usize> = (1..=51).step_by(2).collect();
        let sparse = beat_frames(25, 7, 0..60, &missing3);
        let half = seed(&logits(&sparse), &logits(&[])).unwrap();
        let hg = whole_seed(Some(half.clone())).unwrap();
        assert!((hg.period - 0.5).abs() < 1e-9 && half.times.len() == 27);
    }

    #[test]
    fn seeds_through_jitter_and_rejects_unsteady_or_drifting() {
        let jitter = [0isize, 1, 0, -1];
        let mut bf = vec![4usize];
        for i in 1..60usize {
            let off = if i == 30 { 5 } else { jitter[i % 4] };
            bf.push((7 + 25 * i as isize + off) as usize);
        }
        let s = seed(&logits(&bf), &logits(&[])).unwrap();
        let g = whole_seed(Some(s.clone())).unwrap();
        let b = (g.first - 0.14) / 0.5;
        assert!(
            (g.period - 0.5).abs() < 0.002 && (b - b.round()).abs() < 0.02 && s.times.len() == 58
        );

        assert!(seed(&logits(&beat_frames(25, 7, 0..5, &[])), &logits(&[])).is_none());
        for (first, second) in [(20usize, 31usize), (16, 8), (8, 16), (25, 56)] {
            let swung: Vec<usize> = (0..30)
                .map(|i| 7 + (first + second) * (i / 2) + (i % 2) * first)
                .collect();
            assert!(whole_seed(seed(&logits(&swung), &logits(&[]))).is_none());
        }

        // Drifting tempo.
        let mut drifting = Vec::new();
        let mut x = 7.0f64;
        while x < 1_499.0 {
            drifting.push(x.round() as usize);
            x += 27.0 + 3.0 * x / 1_500.0;
        }
        assert!(seed(&logits(&drifting), &logits(&[])).is_none());

        // Steep drift rejected on 12 s span.
        let mut steep = Vec::new();
        let mut x = 7.0f64;
        while x < 1_499.0 {
            steep.push(x.round() as usize);
            x += 22.0 + 8.0 * x / 1_500.0;
        }
        let s = seed(&logits(&steep), &logits(&[])).unwrap();
        assert!(s.beats(1.0, 0.0, 12).is_none());

        // 60 BPM wobbling 80 ms fails after folding to 120 BPM.
        let wobble: Vec<usize> = (0..30)
            .map(|i| {
                (7.0 + 50.0 * i as f64 + 4.0 * (std::f64::consts::TAU * i as f64 / 8.0).sin())
                    .round() as usize
            })
            .collect();
        assert!(seed(&logits(&wobble), &logits(&[])).is_none());

        // Tempo ramp fails max_offset.
        let ramp: Vec<usize> = (0..17)
            .map(|n| {
                let b = n as f64;
                (7.0 + 33.0 * b + 2.0 * b * (b + 1.0) / 17.0).round() as usize
            })
            .collect();
        let ramp_times: Vec<f64> = ramp
            .iter()
            .map(|&p| p as f64 / BeatMel::FRAMES_PER_SEC)
            .collect();
        let g = grid_from_times(&ramp_times, &[], None, false).unwrap();
        assert!(g.drift <= 0.1 && g.offset > 0.08);
        let s = seed(&logits(&ramp), &logits(&[])).unwrap();
        assert!(s.beats(1.0, 0.0, 12).is_none());
    }

    #[test]
    fn keeps_downbeats_when_halving_fast_tempos() {
        // 184 BPM in bars of four halves to 92 BPM, keeping its bar phase on the halved beats.
        let step = 60.0 / 184.0 * BeatMel::FRAMES_PER_SEC;
        let bf: Vec<usize> = (0..90)
            .map(|i| (7.0 + i as f64 * step).round() as usize)
            .filter(|&f| f < BeatMel::WINDOW_FRAMES)
            .collect();
        let downs: Vec<usize> = (0..bf.len()).step_by(4).map(|i| bf[i]).collect();
        let grid = whole_seed(seed(&logits(&bf), &logits(&downs))).unwrap();
        assert!((60.0 / grid.period - 92.0).abs() < 0.2, "{grid:?}");
        let downbeat = grid.downbeat.unwrap();
        assert!((downbeat - grid.first).abs() < 1e-6, "{grid:?}");
    }

    #[test]
    fn ignores_downbeats_outside_the_meters_span() {
        // Conflicting downbeats in an earlier 100 BPM section never spoil a later 120 BPM span.
        let mut change = beat_frames(30, 7, 0..24, &[]);
        change.extend(beat_frames(25, 750, 0..30, &[]));
        let mut downs = beat_frames(30, 7, (0..24).step_by(3), &[]);
        downs.extend(beat_frames(25, 750, (1..30).step_by(4), &[]));
        downs.sort_unstable();
        let s = seed(&logits(&change), &logits(&downs)).unwrap();
        let tail = s.beats(1.0, -15.0, 15).unwrap();
        assert!(
            (tail.period - 0.5).abs() < 1e-9 && (tail.downbeat.unwrap() - 0.5).abs() < 1e-9,
            "{tail:?}"
        );
    }

    #[test]
    fn accepts_four_unanimous_downbeats() {
        // Slow 75 BPM span with 4 clean downbeats and zero dissenters gets a bar; 1 dissenter rejects.
        let slow = beat_frames(40, 7, 0..20, &[]);
        let clean = beat_frames(40, 7, [1, 5, 9, 13], &[]);
        let barred = seed(&logits(&slow), &logits(&clean))
            .unwrap()
            .beats(1.0, 0.0, 16)
            .unwrap();
        assert!(
            (barred.period - 0.8).abs() < 1e-9 && (barred.downbeat.unwrap() - 0.94).abs() < 1e-9,
            "{barred:?}"
        );
        let split = beat_frames(40, 7, [1, 3, 5, 9, 13], &[]);
        let unbarred = seed(&logits(&slow), &logits(&split))
            .unwrap()
            .beats(1.0, 0.0, 16)
            .unwrap();
        assert!(unbarred.downbeat.is_none(), "{unbarred:?}");
    }

    #[test]
    fn fits_seed_span_and_parity_per_span() {
        let mut change = beat_frames(30, 7, 0..17, &[]);
        change.extend(beat_frames(25, 510, 5..40, &[]));
        let bars_in = beat_frames(25, 510, (3..40).step_by(4), &[]);
        let s = seed(&logits(&change), &logits(&bars_in)).unwrap();
        assert!(whole_seed(Some(s.clone())).is_none());
        let tail = s.beats(1.0, -10.0, 20).unwrap();
        assert!((tail.period - 0.5).abs() < 1e-9);
        assert!((tail.first - 0.2).abs() < 1e-9);
        assert!((tail.downbeat.unwrap() - 1.7).abs() < 1e-9);

        // Coverage threshold.
        let early = seed(&logits(&beat_frames(25, 7, 0..16, &[])), &logits(&[])).unwrap();
        assert!(early.beats(1.0, 0.0, 12).is_some() && early.beats(1.0, 0.0, 25).is_none());

        // Span uses whole window's gap.
        let mut heard = beat_frames(40, 27, 0..36, &[]);
        heard.extend(beat_frames(
            40,
            7,
            (0..36usize).filter(|&i| i < 16 || i.is_multiple_of(4)),
            &[],
        ));
        heard.sort_unstable();
        let s = seed(&logits(&heard), &logits(&[])).unwrap();
        let span = s.beats(1.0, -14.0, 12).unwrap();
        assert!((span.period - 0.8).abs() < 1e-9 && (span.first - 0.14).abs() < 1e-9);

        // Each span votes its own downbeat parity.
        let mut bar_nums: Vec<usize> = (0..=36).step_by(4).collect();
        bar_nums.extend((41..93).step_by(4));
        let s = seed(
            &logits(&beat_frames(16, 7, 0..93, &[])),
            &logits(&beat_frames(16, 7, bar_nums, &[])),
        )
        .unwrap();
        let intro = s.beats(1.0, 0.0, 12).unwrap();
        assert!((intro.period - 0.64).abs() < 1e-9 && (intro.first - 0.14).abs() < 1e-9);
        let tail = s.beats(1.0, -18.0, 12).unwrap();
        assert!((tail.period - 0.64).abs() < 1e-9 && (tail.first - 0.38).abs() < 1e-9);
    }

    #[test]
    fn drops_corrupt_beats_and_snaps_seed_onto_attacks() {
        assert!(serde_json::from_str::<Beats>(r#"{"period":0,"first":0}"#).is_err());
        assert!(serde_json::from_str::<Beats>(r#"{"period":-1,"first":0}"#).is_err());
        assert_eq!(
            serde_json::from_str::<Beats>(r#"{"period":1,"first":0,"downbeat":2}"#).unwrap(),
            Beats {
                period: 1.0,
                first: 0.0,
                downbeat: Some(2.0),
            }
        );

        let rate = f64::from(RATE);
        let period = 60.0 / 124.0 * rate;
        let first = 0.13 * rate;
        let samples = clicks(124.0, 0.13, 20.0);
        let late = Beats {
            period,
            first: first + 0.025 * rate,
            downbeat: Some(first + 0.025 * rate + 2.0 * period),
        };
        let b = analysed_with(&samples, Some(late), None, None)
            .beats
            .unwrap();
        let own = analysed(&samples).beats.unwrap();
        assert!(
            (b.first - own.first).abs() < 0.001 * rate && secs((b.first - first).abs()) < 0.003
        );
        assert!(
            (b.period - period).abs() < 1e-9
                && (b.downbeat.unwrap() - b.first - 2.0 * period).abs() < 1e-6
        );

        // Half a beat off stays untouched.
        let off = Beats {
            period,
            first: first + period / 2.0,
            downbeat: None,
        };
        assert_eq!(
            analysed_with(&samples, Some(off), None, None).beats,
            Some(off)
        );

        // Moves back past frame 0 cleanly, keeping bar phase.
        let late_wrap = Beats {
            period,
            first: 0.02 * rate,
            downbeat: Some(0.02 * rate + 2.0 * period),
        };
        let wrapped = analysed_with(
            &clicks(124.0, period / rate - 0.005, 20.0),
            Some(late_wrap),
            None,
            None,
        )
        .beats
        .unwrap();
        let click = period - 0.005 * rate;
        assert!(secs((wrapped.first - click).abs()) < 0.003);
        assert!((wrapped.downbeat.unwrap() - wrapped.first - period).abs() < 1e-6);
    }

    // --- Beat detection tests ---

    #[test]
    fn finds_tempo_phase_and_downbeats_and_rejects_noise() {
        for bpm in [92.0, 120.0, 128.0, 174.0] {
            let b = analysed(&clicks(bpm, 0.13, 20.0)).beats.unwrap();
            let found = tempo(b);
            let heard = if found < bpm * 0.75 { bpm / 2.0 } else { bpm };
            assert!((found - heard).abs() / heard < 0.002, "{bpm}: {found}");
            assert!(off_grid(secs(b.first), 0.13, 60.0 / bpm) < 0.003);
        }
        assert!(analysed(&noise(20.0, |_| 1.0)).beats.is_none());
        let silence = analysed(&vec![0.0; RATE as usize * 2 * 20]);
        assert!(silence.beats.is_none() && !silence.bass);
        assert!(analysed(&clicks(120.0, 0.0, 3.0)).beats.is_none());

        // Song-time tempo check at half speed.
        let slow = clicks(60.0, 0.13, 20.0);
        assert!(analyse(&slow, RATE, 2, 1.0).beats.is_none());
        assert!((tempo(analyse(&slow, RATE, 2, 0.5).beats.unwrap()) - 60.0).abs() < 0.2);

        // Downbeats.
        let beat = 60.0 / 124.0;
        for phase in 0..4 {
            let b = analysed(&accented(124.0, 20.0, phase)).beats.unwrap();
            assert!(
                off_grid(
                    secs(b.downbeat.unwrap()),
                    0.13 + phase as f64 * beat,
                    4.0 * beat
                ) < 0.012
            );
        }
        // Snares, 3-3-2, swung, triplets, house, breakdowns.
        let snares = mixed(&[
            saw(41.2, 20.0, 0.5),
            taps(150.0, 2.0, 20.0, |k| {
                if k % 8 == 2 || k % 8 == 6 { 0.6 } else { 0.15 }
            }),
        ]);
        assert!(on_the_beat(analysed(&snares).beats, 150.0));
        let tresillo = mixed(&[
            kicks(330.0, 20.0, |k| {
                if matches!(k % 8, 0 | 3 | 6) { 0.6 } else { 0.0 }
            }),
            taps(165.0, 1.0, 20.0, |_| 0.05),
            noise(20.0, |_| 0.02),
        ]);
        assert!(on_the_beat(analysed(&tresillo).beats, 165.0));
        let swung = mixed(&[
            kicks(100.0, 20.0, |_| 0.6),
            taps(100.0, 3.0, 20.0, |k| if k % 3 == 1 { 0.0 } else { 0.2 }),
        ]);
        assert!(on_the_beat(analysed(&swung).beats, 100.0));
        let on = clicks(124.0, 0.13, 20.0);
        let off = clicks(124.0, 0.13 + 30.0 / 124.0, 20.0);
        let breakdown = mixed(&[
            gated(&on, 0.0..8.0),
            gated(&off, 8.0..12.0),
            gated(&on, 12.0..20.0),
        ]);
        assert!(
            off_grid(
                secs(analysed(&breakdown).beats.unwrap().first),
                0.13,
                60.0 / 124.0
            ) < 0.003
        );
        assert!(analysed(&bass(55.0, 20.0, 0.5)).beats.is_none());
    }

    // --- Automix v2 planning tests ---

    #[test]
    fn folds_octaves_with_sqrt_2_boundary() {
        assert_eq!(fold(250.0, 500.0), 500.0);
        assert_eq!(fold(1_000.0, 500.0), 500.0);
        assert_eq!(fold(600.0, 500.0), 600.0);
        assert_eq!(fold(720.0, 500.0), 360.0);
        assert_eq!(fold(700.0, 500.0), 700.0);
    }

    #[test]
    fn blends_fade_outs_builds_and_short_tracks() {
        let len = blend_secs(&noise(20.0, fade_out_gain));
        assert!((9.0..=10.0).contains(&len), "{len} s");
        assert_eq!(blend_secs(&noise(20.0, |_| 1.0)), MIN_SECS);
        assert_eq!(
            blend_secs(&noise(24.0, |t| if t < 10.0 { 1.0 } else { 0.25 })),
            MIN_SECS
        );
        assert_eq!(blend_secs(&noise(20.0, bars)), MIN_SECS);

        // Quiet build only checks the first 12 s.
        let tail = analysed(&noise(20.0, |_| 1.0));
        for quiet in [7.0, 11.5] {
            let intro = analysed(&noise(12.0, |t| if t < quiet { 0.1 } else { 1.0 }));
            assert!((secs(plan(&tail, &intro).frames as f64) - quiet).abs() < 0.4);
        }
        let late = plan(
            &tail,
            &analysed(&noise(30.0, |t| if t < 20.0 { 0.1 } else { 1.0 })),
        );
        assert_eq!(secs(late.frames as f64), MIN_SECS);

        // Short tail and short intro each cap at half their length.
        let short_intro = plan(
            &analysed(&noise(20.0, fade_out_gain)),
            &analysed(&noise(5.0, |_| 1.0)),
        );
        assert_eq!(secs(short_intro.frames as f64), 2.5);
        let short_tail = noise(5.0, |t| {
            10f32.powf(-2.0 * ((t - 1.0).max(0.0) / 4.0) as f32)
        });
        let mix = plan(&analysed(&short_tail), &analysed(&noise(12.0, |_| 1.0)));
        assert_eq!(secs(mix.frames as f64), 2.5);
    }

    #[test]
    fn synced_plans_respect_tempi_phrases_harmony_room_and_voices() {
        let (in_tune, detuned, apart) = (
            key_tone(0, false, 0.0),
            key_tone(0, false, 45.0),
            key_tone(1, false, 0.0),
        );

        // Equal tempi play as is without decks, even when stretching isn't available.
        let (tail, intro) = kicked_pair(124.0, 124.0, (None, None));
        let found = synced_v(&tail, &intro, voices(30.0, 30.0)).unwrap();
        assert!(
            found.stretched.is_none()
                && found.landing == Landing::Phrase
                && sizes(found.layout) == [4, 2, 2]
        );
        assert!(
            super::synced(
                &tail,
                &intro,
                f64::from(RATE),
                usize::MAX,
                voices(30.0, 30.0),
                Harmony::Unknown,
                false,
            )
            .is_some()
        );

        // Near tempi (1%) stretch on one clock over 8 bars when singing is clear, 4 when unknown.
        let (tail, intro) = kicked_pair(120.0, 121.2, (None, None));
        let unknown = synced(&tail, &intro).unwrap();
        assert!(unknown.stretched.is_some() && bars_run(&unknown) == 4);
        let clear = synced_v(&tail, &intro, voices(30.0, 30.0)).unwrap();
        assert!(clear.stretched.is_some() && sizes(clear.layout) == [4, 2, 2]);

        // Harmony determines bar count: agree 8, apart 4, detuned 3.
        for (out, next) in [(120.0, 121.2), (120.0, 120.0)] {
            let got: Vec<usize> = [
                key_tone(0, false, -25.0),
                key_tone(7, false, 0.0),
                apart.clone(),
                detuned.clone(),
            ]
            .into_iter()
            .map(|tone| {
                let (t, i) = seeded_pair(out, next, (Some(in_tune.clone()), Some(tone)));
                let s = synced_v(&t, &i, voices(30.0, 30.0)).unwrap();
                assert_eq!(s.stretched.is_some(), out != next);
                bars_run(&s)
            })
            .collect();
            assert_eq!(got, [8, 8, 4, 3]);
        }

        // Keys apart cap 130.1 -> 137.9 at 4 bars (1+2+1).
        let (fast, faster) =
            kicked_pair(130.1, 137.9, (Some(in_tune.clone()), Some(apart.clone())));
        assert_eq!(
            synced_v(&fast, &faster, voices(30.0, 30.0)).map(|s| sizes(s.layout)),
            Some([1, 2, 1])
        );

        // 123.1 -> 107.6 (16 bars > 30 s) picks 8 bars with steeper ramp (1+6+1).
        let (slow, slower) = kicked_pair(
            123.1,
            107.6,
            (Some(in_tune.clone()), Some(key_tone(7, false, 0.0))),
        );
        assert_eq!(
            synced_v(&slow, &slower, voices(30.0, 30.0)).map(|s| sizes(s.layout)),
            Some([1, 6, 1])
        );

        // Past 25% cap is unsynced (echo on hard end, sweep on fade).
        let hard = clicks(120.0, 0.21, 34.0);
        let intro_far = analysed(&clicks(95.2, 0.37, 30.0));
        let mix = plan(&analysed(&hard), &intro_far);
        assert!(matches!(mix.style, Style::Echo { .. }) && mix.decks.is_none());
        let faded = plan(&analysed(&shaped(&hard, late_fade)), &intro_far);
        assert_eq!(faded.style, Style::Sweep { skew: false });

        // Double time folds an octave down.
        let (t, i) = seeded_pair(75.0, 140.0, (None, None));
        let s = synced_v(&t, &i, voices(30.0, 30.0)).unwrap();
        let (_, decks) = s.stretched.as_ref().unwrap();
        assert!((decks.incoming.song_frames(1_000.0) / 1_000.0 - 75.0 / 70.0).abs() < 1e-3);

        // Bass trades on the ramp's middle downbeat (5 bars in for 4+2+2).
        let (t, i) = kicked_pair(120.0, 124.0, (None, None));
        let s = synced_v(&t, &i, voices(30.0, 30.0)).unwrap();
        let (clock, decks) = s.stretched.as_ref().unwrap();
        assert_eq!(sizes(s.layout), [4, 2, 2]);
        let end = clock.frame_at(20.0);
        assert!(((s.trade.0 + s.trade.1) as f64 - end).abs() <= 2.0);
        let played = decks.incoming.song_frames((s.trade.0 + s.trade.1) as f64)
            - decks.incoming.song_frames(s.trade.0 as f64);
        assert!((secs(played) - 30.0 / 124.0).abs() < 0.002);

        // Room constraint: 3 s holds no synced blend, 6 s holds 2 bars, 14 s holds 4, 24 s holds 8.
        let room_bars: Vec<usize> = [3.0, 6.0, 14.0, 24.0]
            .into_iter()
            .map(|limit| {
                let room = (limit * f64::from(RATE)) as usize;
                let m = super::plan(&t, &i, f64::from(RATE), room, voices(30.0, 30.0), true);
                assert!(m.start >= t.frames.saturating_sub(room));
                if m.decks.is_some() {
                    (m.frames as f64 / (2.0 * f64::from(RATE))).round() as usize
                } else {
                    0
                }
            })
            .collect();
        assert_eq!(room_bars, [0, 2, 4, 8]);

        // Without stretch support, mismatched tempi fall back to an unsynced sweep or echo.
        let no_stretch = super::plan(
            &t,
            &i,
            f64::from(RATE),
            usize::MAX,
            voices(30.0, 30.0),
            false,
        );
        assert!(
            no_stretch.decks.is_none()
                && matches!(no_stretch.style, Style::Echo { .. } | Style::Sweep { .. })
        );

        // Detuned keeps fade-out via longer lead-in, unknown/flat tones act like bare.
        let bare = plan(&tail, &intro);
        assert_eq!(
            plan(
                &analysed_with(&accented(120.0, 34.0, 1), None, None, Some(in_tune.clone())),
                &analysed_with(&accented(121.2, 30.0, 0), None, None, Some(flat_tone())),
            )
            .frames,
            bare.frames
        );
    }

    #[test]
    fn reads_voices_from_lyrics_or_analysed_voice() {
        let rate = f64::from(RATE);
        let heard = |voice| analysed_with(&stereo(3.0, |_| 0.0), None, voice, None);
        let sung_over = heard(Some(Voice::Sung {
            first: 0.5 * rate,
            last: 2.0 * rate,
        }));
        let unknown = heard(None);
        let unsung = heard(Some(Voice::Unsung));

        let read = Voices::new(
            &Sung {
                current: Some(vec![10.0..12.0, 170.0..176.0]),
                next: Some(vec![0.2..0.5, 2.0..3.0]),
            },
            &sung_over,
            &sung_over,
            180.0,
            0.8,
            rate,
        );
        assert_eq!(read.last, Some(4.0 * rate));
        assert_eq!(read.first, Some(1.2 * rate));
        assert_eq!(read.longest(rate), Some((5.2 + SUNG_SLACK_SECS) * rate));
        assert!(read.apart(10.0 * rate, f64::INFINITY, |f| f - 3.4 * rate, |f| f, rate));
        assert!(!read.apart(10.0 * rate, f64::INFINITY, |f| f - 3.2 * rate, |f| f, rate));

        let from_sound = Voices::new(&Sung::default(), &sung_over, &sung_over, 180.0, 0.8, rate);
        assert_eq!(from_sound.last, Some(rate));
        assert_eq!(from_sound.first, Some(0.5 * rate));
        assert_eq!(from_sound.longest(rate), Some(1.5 * rate));
        assert!(!from_sound.apart(10.0 * rate, f64::INFINITY, |f| f - 3.4 * rate, |f| f, rate));

        let clear = Voices::new(
            &Sung {
                current: Some(Vec::new()),
                next: Some(vec![0.2..0.5]),
            },
            &unsung,
            &unsung,
            180.0,
            0.8,
            rate,
        );
        assert_eq!(
            (clear.last, clear.first),
            (Some(3.0 * rate), Some(3.0 * rate))
        );
        let none = Voices::new(&Sung::default(), &unknown, &unknown, 180.0, 0.8, rate);
        assert!(
            !none.known()
                && none.apart(10.0 * rate, f64::INFINITY, |f| f - 10.0 * rate, |f| f, rate)
        );
    }

    #[test]
    fn mixes_half_and_double_time_within_tight_voices() {
        let rate = f64::from(RATE);
        let signal = mixed(&[bass(60.0, 33.0, 0.8), noise(33.0, |_| 0.2)]);
        let intro_signal = &signal[..(30.0 * rate) as usize * 2];
        let in_period = 60.0 / 180.0 * rate;
        let first = 0.13 * rate;
        let intros: Vec<Analysis> = (0..4)
            .map(|phase| {
                analysed_with(
                    intro_signal,
                    Some(Beats {
                        period: in_period,
                        first,
                        downbeat: Some(first + phase as f64 * in_period),
                    }),
                    None,
                    None,
                )
            })
            .collect();
        let room = (53.9 * rate) as usize;
        let tight = voices(2.8, 3.0);
        for length in [30.0, 30.7, 31.4, 32.1] {
            let tail = analysed_with(
                &signal[..(length * rate) as usize * 2],
                Some(steady_beats(89.0, true)),
                None,
                None,
            );
            let out = tail.beats.unwrap();
            for (phase, intro) in intros.iter().enumerate() {
                let next = intro.beats.unwrap();
                let heard = harmony(
                    tail.tone.as_ref().and_then(Tone::key),
                    intro.tone.as_ref().and_then(Tone::key),
                );
                let found = super::synced(&tail, intro, rate, room, tight, heard, true)
                    .unwrap_or_else(|| panic!("{length} s, phase {phase}"));
                let mix = super::plan(&tail, intro, rate, room, tight, true);
                let Style::Blend { trade: Some(trade) } = mix.style else {
                    panic!("{length} s, phase {phase}: {mix:?}");
                };
                assert!(
                    trade.1 > 0
                        && (fold(next.period, out.period) - 60.0 * rate / 90.0).abs() < 1e-6,
                    "{mix:?}"
                );
                let in_anchor = if found.landing == Landing::Beat {
                    next.first
                } else {
                    next.downbeat.unwrap_or(next.first)
                };
                let out_anchor = if found.landing == Landing::Beat {
                    out.first
                } else {
                    out.downbeat.unwrap_or(out.first)
                };
                let grid_step = if found.landing == Landing::Beat {
                    out.period
                } else {
                    4.0 * out.period
                };
                let played = mix
                    .decks
                    .as_ref()
                    .map_or(in_anchor, |d| d.incoming.played_frames(in_anchor));
                let landed = mix.start as f64
                    + mix
                        .decks
                        .as_ref()
                        .map_or(played, |d| d.outgoing.song_frames(played));
                assert!(
                    off_grid(secs(landed), secs(out_anchor), secs(grid_step)) < 0.002,
                    "{length} s, phase {phase}: {mix:?}"
                );
                assert!(
                    tight.apart(
                        tail.frames as f64,
                        mix.frames as f64,
                        |f| mix.decks.as_ref().map_or(f - mix.start as f64, |d| d
                            .outgoing
                            .played_frames(f - mix.start as f64)),
                        |f| mix
                            .decks
                            .as_ref()
                            .map_or(f, |d| d.incoming.played_frames(f)),
                        rate,
                    ),
                    "{length} s, phase {phase}: {mix:?}"
                );
            }
        }
    }

    #[test]
    fn aligns_half_time_incoming_bars_and_bass_trade() {
        let rate = f64::from(RATE);
        let signal = mixed(&[bass(60.0, 34.0, 0.8), noise(34.0, |_| 0.2)]);
        let intro_signal = &signal[..(30.0 * rate) as usize * 2];
        let tail = analysed_with(&signal, Some(steady_beats(180.0, true)), None, None);
        for (in_bpm, budget) in [
            (89.0, voices(30.0, 30.0)),
            (89.0, voices(4.0, 2.0)),
            (89.0, voices(1.5, 1.5)),
            (90.0, voices(30.0, 30.0)),
        ] {
            let intro = analysed_with(intro_signal, Some(steady_beats(in_bpm, true)), None, None);
            let next = intro.beats.unwrap();
            let in_downbeat = next.downbeat.unwrap();
            let in_bar = 4.0 * secs(next.period);
            let found = synced_v(&tail, &intro, budget).unwrap();
            assert!(
                found.landing != Landing::Beat && bars_run(&found).is_multiple_of(2),
                "{in_bpm}: {found:?}"
            );
            let decks = found.stretched.as_ref().map(|(_, d)| d);
            let end_song = decks.map_or(found.frames as f64, |d| {
                d.incoming.song_frames(found.frames as f64)
            });
            let bars = bars_run(&found);
            let limit = if decks.is_some() || in_bpm == 90.0 {
                0.002
            } else {
                0.1 * 60.0 / 180.0 + 0.002
            };
            assert!(
                off_grid(secs(end_song - in_downbeat), 0.0, in_bar) < limit,
                "{in_bpm}: end off incoming bar, {found:?}"
            );
            let trade_end = (found.trade.0 + found.trade.1) as f64;
            let traded_song = decks.map_or(trade_end, |d| d.incoming.song_frames(trade_end));
            if bars > 2 {
                assert!(
                    off_grid(secs(traded_song - in_downbeat), 0.0, in_bar) < limit,
                    "{in_bpm}: trade off incoming bar, {found:?}"
                );
            } else {
                assert!(
                    trade_end < found.frames as f64,
                    "{in_bpm}: 1-bar half-time trades mid-blend, {found:?}"
                );
            }
            if in_bpm == 89.0 {
                let mix = plan_v(&tail, &intro, budget);
                assert!(matches!(mix.style, Style::Blend { .. }), "{mix:?}");
                let out = tail.beats.unwrap();
                assert!((fold(next.period, out.period) - 60.0 * rate / 178.0).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn ignores_outgoing_singing_past_the_blends_cut_end() {
        let rate = f64::from(RATE);
        let cut = Voices {
            last: Some(0.2 * rate),
            first: Some(5.8 * rate),
            timed: false,
        };
        assert!(cut.apart(10.0 * rate, 5.5 * rate, |f| f - 2.0 * rate, |f| f, rate));
        assert!(!cut.apart(10.0 * rate, f64::INFINITY, |f| f - 2.0 * rate, |f| f, rate));
        let tail = analysed_with(
            &noise(32.3, |_| 1.0),
            Some(steady_beats(89.0, true)),
            None,
            None,
        );
        let intro = analysed_with(
            &noise(30.0, |_| 1.0),
            Some(steady_beats(90.0, true)),
            None,
            None,
        );
        let found = synced_v(&tail, &intro, cut).unwrap();
        assert!(
            found.landing == Landing::Bar && bars_run(&found) == 2,
            "{found:?}"
        );
    }

    #[test]
    fn falls_back_to_beat_alignment_when_bars_miss_voices() {
        let rate = f64::from(RATE);
        let tail = analysed_with(
            &noise(33.8, |_| 1.0),
            Some(steady_beats(120.0, true)),
            None,
            None,
        );
        let in_period = 60.0 / 124.0 * rate;
        let first = 0.13 * rate;
        let intro = analysed_with(
            &noise(30.0, |_| 1.0),
            Some(Beats {
                period: in_period,
                first,
                downbeat: Some(first + 3.0 * in_period),
            }),
            None,
            None,
        );
        let tight = Voices {
            last: Some(0.5 * rate),
            first: Some(4.5 * rate),
            timed: false,
        };
        let found = synced_v(&tail, &intro, tight).unwrap();
        assert!(
            found.landing == Landing::Beat && found.stretched.is_some() && bars_run(&found) == 2,
            "{found:?}"
        );
        let (out, next) = (tail.beats.unwrap(), intro.beats.unwrap());
        let (_, decks) = found.stretched.as_ref().unwrap();
        let landed = found.start as f64
            + decks
                .outgoing
                .song_frames(decks.incoming.played_frames(next.first));
        assert!(
            off_grid(secs(landed), secs(out.first), secs(out.period)) < 0.002,
            "{found:?}"
        );
    }

    #[test]
    fn echo_requires_at_least_two_beats() {
        let short = analysed_with(
            &noise(1.5, |_| 1.0),
            Some(steady_beats(75.0, false)),
            None,
            None,
        );
        let intro = analysed_with(
            &noise(30.0, |_| 1.0),
            Some(steady_beats(120.0, false)),
            None,
            None,
        );
        let mix = plan(&short, &intro);
        assert!(!matches!(mix.style, Style::Echo { .. }), "{mix:?}");
        let full = analysed(&clicks(120.0, 0.21, 20.0));
        let normal = plan(&full, &analysed(&clicks(95.2, 0.37, 20.0)));
        assert!(matches!(normal.style, Style::Echo { .. }), "{normal:?}");
    }

    #[test]
    fn scales_analysis_across_sample_rates() {
        let (src_rate, dst_rate) = (44_100u32, 48_000u32);
        let (src_f, dst_f) = (f64::from(src_rate), f64::from(dst_rate));
        let ratio = dst_f / src_f;
        let measure = |len_secs: f64,
                       seed: Option<Beats>,
                       voice: Option<Voice>,
                       tone: Option<Tone>,
                       gain: &dyn Fn(f64) -> f32|
         -> Analysis {
            let frames = (len_secs * src_f) as usize;
            let mut draw = white(1);
            let mut samples = Vec::with_capacity(frames * 2);
            for f in 0..frames {
                let g = gain(f as f64 / src_f);
                samples.push(draw() * g);
                samples.push(draw() * g);
            }
            let mut meter = Meter::new(src_rate, frames, 1.0);
            meter.add(&samples, 2);
            meter.analysis(frames, seed, voice, tone)
        };
        let in_tune = key_tone(0, false, 0.0);
        let seed = Beats {
            period: 60.0 / 120.0 * src_f,
            first: 0.13 * src_f,
            downbeat: Some(0.63 * src_f),
        };
        let src = measure(
            20.0,
            Some(seed),
            Some(Voice::Sung {
                first: 1.5 * src_f,
                last: 14.0 * src_f,
            }),
            Some(in_tune),
            &|_| 1.0,
        );
        let dst = src.scaled(ratio);
        assert_eq!(dst.frames, (src.frames as f64 * ratio).round() as usize);
        assert_eq!(dst.bass, src.bass);
        assert_eq!(dst.tone, src.tone);
        let (b_src, b_dst) = (src.beats.unwrap(), dst.beats.unwrap());
        assert!((b_dst.period - b_src.period * ratio).abs() < 1e-6);
        assert!((b_dst.first - b_src.first * ratio).abs() < 1e-6);
        assert!((b_dst.downbeat.unwrap() - b_src.downbeat.unwrap() * ratio).abs() < 1e-6);
        let Some(Voice::Sung { first, last }) = dst.voice else {
            panic!("expected sung voice, got {:?}", dst.voice);
        };
        assert!((first - 1.5 * dst_f).abs() < 1e-6 && (last - 14.0 * dst_f).abs() < 1e-6);
        assert_eq!(
            measure(4.0, None, Some(Voice::Unsung), None, &|_| 1.0)
                .scaled(ratio)
                .voice,
            Some(Voice::Unsung)
        );
        assert_eq!(
            measure(4.0, None, None, None, &|_| 1.0).scaled(ratio).voice,
            None
        );

        let loud = measure(12.0, None, None, None, &|_| 1.0);
        let faded = measure(20.0, None, None, None, &fade_out_gain);
        let fade44 = super::plan(&faded, &loud, src_f, usize::MAX, Voices::default(), true);
        let fade48 = super::plan(
            &faded.scaled(ratio),
            &loud.scaled(ratio),
            dst_f,
            usize::MAX,
            Voices::default(),
            true,
        );
        assert!(
            fade48.frames as f64 / dst_f > 8.0
                && (fade48.frames as f64 / dst_f - fade44.frames as f64 / src_f).abs() < 0.01
        );

        let hard = measure(20.0, None, None, None, &|_| 1.0);
        let build = measure(12.0, None, None, None, &|t| if t < 7.0 { 0.1 } else { 1.0 });
        let build44 = super::plan(&hard, &build, src_f, usize::MAX, Voices::default(), true);
        let build48 = super::plan(
            &hard.scaled(ratio),
            &build.scaled(ratio),
            dst_f,
            usize::MAX,
            Voices::default(),
            true,
        );
        assert!(
            build48.frames as f64 / dst_f > 6.0
                && (build48.frames as f64 / dst_f - build44.frames as f64 / src_f).abs() < 0.01
        );

        let distant = super::plan(
            &dst,
            &analysed_with(
                &noise(30.0, |_| 1.0),
                Some(steady_beats(95.2, false)),
                None,
                None,
            ),
            dst_f,
            usize::MAX,
            Voices::default(),
            true,
        );
        let Style::Echo { beat } = distant.style else {
            panic!("expected echo out, got {distant:?}");
        };
        assert!(beat.abs_diff(24_000) < 50, "{distant:?}");
    }

    #[test]
    fn trades_mid_bar_on_one_bar_as_is_blend() {
        let tail = analysed_with(
            &noise(34.0, |_| 1.0),
            Some(steady_beats(89.0, true)),
            None,
            None,
        );
        let intro = analysed_with(
            &noise(30.0, |_| 1.0),
            Some(steady_beats(89.0, true)),
            None,
            None,
        );
        let found = synced_v(&tail, &intro, voices(2.0, 2.0)).unwrap();
        assert!(
            bars_run(&found) == 1 && found.stretched.is_none(),
            "{found:?}"
        );
        let ratio = (found.trade.0 + found.trade.1) as f64 / found.frames as f64;
        assert!(
            ratio > 0.35 && ratio < 0.70,
            "expected mid-bar trade, ended at {ratio}"
        );
    }

    #[test]
    fn does_not_apply_timed_slack_past_the_blends_cut_end() {
        let rate = f64::from(RATE);
        let active = Voices {
            last: Some(0.0),
            first: Some(1.5 * rate),
            timed: true,
        };
        assert!(!active.apart(10.0 * rate, 3.0 * rate, |f| f, |f| f, rate));
        let finishing = Voices {
            last: Some(7.2 * rate),
            first: Some(1.5 * rate),
            timed: true,
        };
        assert!(finishing.apart(10.0 * rate, 3.0 * rate, |f| f, |f| f, rate));
    }

    #[test]
    fn preserves_strong_beat_parity_when_double_time_falls_back_to_beat_alignment() {
        let rate = f64::from(RATE);
        let tail = analysed_with(
            &noise(33.8, |_| 1.0),
            Some(steady_beats(85.0, true)),
            None,
            None,
        );
        let in_period = 60.0 / 176.0 * rate;
        let first = 0.05 * rate;
        let intro = analysed_with(
            &noise(30.0, |_| 1.0),
            Some(Beats {
                period: in_period,
                first,
                downbeat: Some(first + 3.0 * in_period),
            }),
            None,
            None,
        );
        let found = synced_v(&tail, &intro, voices(2.0, 4.5)).unwrap();
        assert_eq!(found.landing, Landing::Beat, "{found:?}");
        let (out, next) = (tail.beats.unwrap(), intro.beats.unwrap());
        let (_, decks) = found.stretched.as_ref().unwrap();
        let in_bar = next.downbeat.unwrap();
        let landed = found.start as f64
            + decks
                .outgoing
                .song_frames(decks.incoming.played_frames(in_bar));
        assert!(
            off_grid(secs(landed), secs(out.first), secs(out.period)) < 0.002,
            "downbeat landed off-beat: {found:?}"
        );
    }

    #[test]
    fn echoes_over_two_to_three_beats_when_sung_window_is_short() {
        let rate = f64::from(RATE);
        let tail = analysed_with(
            &noise(34.0, |_| 1.0),
            Some(steady_beats(70.0, false)),
            None,
            None,
        );
        let intro = analysed_with(
            &noise(30.0, |_| 1.0),
            Some(steady_beats(110.0, false)),
            None,
            None,
        );
        let untimed = Voices {
            last: Some(1.2 * rate),
            first: Some(1.3 * rate),
            timed: false,
        };
        let mix = plan_v(&tail, &intro, untimed);
        let Style::Echo { beat } = mix.style else {
            panic!("expected shorter echo out, got {mix:?}");
        };
        assert!(
            mix.frames >= 2 * beat && (mix.frames as f64) <= 2.5 * rate + 1.0,
            "{mix:?}"
        );
    }

    #[test]
    fn syncs_detuned_half_time_pairs_on_whole_incoming_bars() {
        let (in_tune, detuned) = (key_tone(0, false, 0.0), key_tone(0, false, 45.0));
        let (tail, intro) = seeded_pair(180.0, 89.0, (Some(in_tune), Some(detuned)));
        let found = synced_v(&tail, &intro, voices(30.0, 30.0)).unwrap();
        assert!(
            found.landing == Landing::Bar && bars_run(&found) == 2,
            "{found:?}"
        );
    }

    #[test]
    fn skips_stretched_decks_outside_stretch_rate_range() {
        let rate = 12_000u32;
        let rate_f = f64::from(rate);
        let frames = (30.0 * rate_f) as usize;
        let bed = vec![0.5f32; frames * 2];
        let make = |bpm: f64| {
            let period = 60.0 / bpm * rate_f;
            let mut meter = Meter::new(rate, frames, 1.0);
            meter.add(&bed, 2);
            meter.analysis(
                frames,
                Some(Beats {
                    period,
                    first: 0.1 * rate_f,
                    downbeat: Some(0.1 * rate_f),
                }),
                Some(Voice::Unsung),
                None,
            )
        };
        let can_stretch = stretch::Reader::RATES.contains(&rate_f);
        assert!(!can_stretch);
        assert!(
            super::synced(
                &make(120.0),
                &make(126.0),
                rate_f,
                usize::MAX,
                Voices::default(),
                Harmony::Unknown,
                can_stretch,
            )
            .is_none()
        );
        // Matching tempi still sync as is without a stretch deck.
        assert!(
            super::synced(
                &make(120.0),
                &make(120.0),
                rate_f,
                usize::MAX,
                Voices::default(),
                Harmony::Unknown,
                can_stretch,
            )
            .is_some()
        );
    }

    #[test]
    fn preserves_strong_beat_parity_when_half_time_falls_back_to_beat_alignment() {
        let rate = f64::from(RATE);
        let out_period = 60.0 / 180.0 * rate;
        let tail = analysed_with(
            &noise(30.35, |_| 1.0),
            Some(Beats {
                period: out_period,
                first: 0.0,
                downbeat: Some(0.0),
            }),
            None,
            None,
        );
        let intro = analysed_with(
            &noise(30.0, |_| 1.0),
            Some(Beats {
                period: 60.0 / 89.0 * rate,
                first: 0.1 * rate,
                downbeat: None,
            }),
            None,
            None,
        );
        let found = synced_v(&tail, &intro, voices(2.5, 2.5)).unwrap();
        assert_eq!(found.landing, Landing::Beat, "{found:?}");
        let (out, next) = (tail.beats.unwrap(), intro.beats.unwrap());
        let out_downbeat = out.downbeat.unwrap();
        let decks = found.stretched.as_ref().map(|(_, d)| d);
        let played = decks.map_or(next.first, |d| d.incoming.played_frames(next.first));
        let landed = found.start as f64 + decks.map_or(played, |d| d.outgoing.song_frames(played));
        assert!(
            off_grid(secs(landed), secs(out_downbeat), 2.0 * secs(out.period)) < 0.002,
            "landed off strong beat: {found:?}"
        );
    }

    #[test]
    fn rejects_corrupt_persisted_analyses_without_trapping() {
        let bad = [
            r#"{"frames":-5,"bass":false,"outro":0,"build":0,"endsLoud":true}"#,
            r#"{"frames":999999999999,"bass":false,"outro":0,"build":0,"endsLoud":true}"#,
            r#"{"frames":48000,"bass":false,"outro":-1,"build":0,"endsLoud":true}"#,
            r#"{"frames":48000,"beats":{"period":1e30,"first":0},"bass":false,"outro":0,"build":0,"endsLoud":true}"#,
            r#"{"frames":48000,"beats":{"period":24000,"first":-100},"bass":false,"outro":0,"build":0,"endsLoud":true}"#,
            r#"{"frames":48000,"bass":false,"voice":{"sung":{"first":100,"last":50}},"outro":0,"build":0,"endsLoud":true}"#,
        ];
        for json in bad {
            assert!(serde_json::from_str::<Analysis>(json).is_err(), "{json}");
        }
        let bad_tails = [
            r#"{"end":-10,"analysis":{"frames":48000,"bass":false,"outro":0,"build":0,"endsLoud":true}}"#,
            r#"{"end":9999999999999,"analysis":{"frames":48000,"bass":false,"outro":0,"build":0,"endsLoud":true}}"#,
        ];
        for json in bad_tails {
            assert!(
                serde_json::from_str::<TailAnalysis>(json).is_err(),
                "{json}"
            );
        }
    }

    // --- Mixer tests (including Echo v2 seam fix) ---

    const STYLES: [Style; 7] = [
        Style::CROSSFADE,
        Style::Blend {
            trade: Some((2_000, 500)),
        },
        Style::Sweep { skew: false },
        Style::Sweep { skew: true },
        Style::Echo { beat: 1_100 },
        Style::Fade(FadeCurve::Linear),
        Style::Fade(FadeCurve::Smooth),
    ];

    #[test]
    fn crossfade_curves_meet_halfway_and_keep_their_shape() {
        for curve in [FadeCurve::EqualPower, FadeCurve::Linear, FadeCurve::Smooth] {
            assert_eq!(faded(curve, 0.0), (0.0, 1.0), "{curve:?}");
            assert!(faded(curve, 1.0).0 == 1.0 && faded(curve, 1.0).1.abs() < 1e-6);
            let (rise, fall) = faded(curve, 0.5);
            assert!((rise - fall).abs() < 1e-6, "{curve:?}");
        }
        // Equal power keeps the power whole; the others keep the level whole.
        for t in [0.1, 0.3, 0.7] {
            let (rise, fall) = faded(FadeCurve::EqualPower, t);
            assert!((rise * rise + fall * fall - 1.0).abs() < 1e-5);
            for curve in [FadeCurve::Linear, FadeCurve::Smooth] {
                let (rise, fall) = faded(curve, t);
                assert!((rise + fall - 1.0).abs() < 1e-6);
            }
        }
        // The S-curve starts and ends gentler than a straight line.
        assert!(faded(FadeCurve::Smooth, 0.1).0 < faded(FadeCurve::Linear, 0.1).0);
        assert!(faded(FadeCurve::Smooth, 0.9).0 > faded(FadeCurve::Linear, 0.9).0);
    }

    #[test]
    fn ends_every_style_on_incoming_and_matches_split_packets() {
        for style in STYLES {
            let mut mixer = Mixer::new(4_800, style, RATE, 2);
            let mut frame = [0.0; 2];
            for _ in 0..4_800 {
                frame = [0.5, -0.25];
                mixer.mix(&mut frame, &[0.9, 0.9], 1.0);
            }
            assert!((frame[0] - 0.5).abs() < 1e-3 && (frame[1] + 0.25).abs() < 1e-3);
        }

        let tail: Vec<f32> = (0..9_600).map(|i| (i as f32 * 0.01).sin()).collect();
        let new: Vec<f32> = (0..9_600).map(|i| (i as f32 * 0.03).cos()).collect();
        for style in STYLES {
            let run = |part: usize| {
                let mut mixer = Mixer::new(4_800, style, RATE, 2);
                let mut out = new.clone();
                for (n, o) in out.chunks_mut(part).zip(tail.chunks(part)) {
                    mixer.mix(n, o, 0.5);
                }
                out
            };
            assert_eq!(run(122), run(9_600), "{style:?}");
        }
    }

    #[test]
    fn echoes_first_beat_dry_and_crossfades_into_damped_repeats() {
        let beat = 4_800;
        let mut mixer = Mixer::new(4 * beat, Style::Echo { beat }, RATE, 1);
        let mut heard = Vec::with_capacity(4 * beat);
        for i in 0..4 * beat {
            let mut frame = [0.0];
            let old = (TAU * 440.0 * i as f32 / RATE as f32).sin() * 0.5;
            mixer.mix(&mut frame, &[old], 1.0);
            heard.push(frame[0]);
        }
        let peak = |r: std::ops::Range<usize>| heard[r].iter().fold(0.0f32, |m, s| m.max(s.abs()));
        let closing = peak(beat * 3 / 4..beat);
        let seam = peak(beat + 192..beat + 288);
        let second = peak(beat + 960..2 * beat);
        let third = peak(2 * beat..3 * beat);
        let end = peak(4 * beat - 48..4 * beat);
        assert!(closing > 0.45, "first beat whole to end: {closing}");
        assert!(seam > 0.2 && seam < 0.45, "smooth seam: {seam}");
        assert!(
            second > 0.15 && second < 0.3,
            "first echo one feedback down: {second}"
        );
        assert!(third < second * 0.6 && third > 0.05, "fed back: {third}");
        assert!(end < 0.01, "rung out: {end}");

        // Echo keeps ringing even if outgoing ends right after the first beat.
        let mut short = Mixer::new(4 * beat, Style::Echo { beat }, RATE, 1);
        let mut ring = Vec::with_capacity(4 * beat);
        for i in 0..4 * beat {
            let mut frame = [0.0];
            let old = if i < beat {
                (TAU * 440.0 * i as f32 / RATE as f32).sin() * 0.5
            } else {
                0.0
            };
            short.mix(&mut frame, &[old], 1.0);
            ring.push(frame[0]);
        }
        let tail_peak = ring[beat..2 * beat]
            .iter()
            .fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(
            tail_peak > 0.15,
            "rings on after outgoing ends: {tail_peak}"
        );
    }

    fn tone_wave(hz: f32, frames: usize, rate: u32, phase: f32, amp: f32) -> Vec<f32> {
        (0..frames)
            .map(|i| amp * (TAU * hz * i as f32 / rate as f32 + phase).sin())
            .collect()
    }

    fn envelope(samples: &[f32], hz: f32, centre: usize, gain: impl Fn(usize) -> f32) -> f32 {
        let width = ((f64::from(RATE) / f64::from(hz)) as usize).max(48);
        let start = centre.saturating_sub(width / 2);
        let end = (start + width).min(samples.len());
        let mut sum = 0.0f64;
        for (i, &s) in samples.iter().enumerate().take(end).skip(start) {
            let scaled = f64::from(s) / f64::from(gain(i));
            sum += scaled * scaled;
        }
        (2.0 * sum / (end - start) as f64).sqrt() as f32
    }

    fn mixed_left_gain(
        incoming: &[f32],
        outgoing: &[f32],
        style: Style,
        rate: u32,
        old_gain: f32,
    ) -> Vec<f32> {
        let frames = incoming.len();
        let mut new: Vec<f32> = incoming.iter().flat_map(|&s| [s, s]).collect();
        let old: Vec<f32> = outgoing.iter().flat_map(|&s| [s, s]).collect();
        let mut mixer = Mixer::new(frames, style, rate, 2);
        mixer.mix(&mut new, &old, old_gain);
        new.as_chunks::<2>().0.iter().map(|f| f[0]).collect()
    }

    fn mixed_left(incoming: &[f32], outgoing: &[f32], style: Style, rate: u32) -> Vec<f32> {
        mixed_left_gain(incoming, outgoing, style, rate, 1.0)
    }

    #[test]
    fn trades_the_bass_rather_than_summing_it() {
        let peak = mixed_left(
            &tone_wave(50.0, 48_000, RATE, 0.3, 1.0),
            &tone_wave(50.0, 48_000, RATE, 0.0, 1.0),
            Style::Blend {
                trade: Some((24_000, 4_800)),
            },
            RATE,
        )
        .into_iter()
        .map(f32::abs)
        .fold(0.0f32, f32::max);
        assert!(peak < 1.05, "peaked at {peak}");
    }

    #[test]
    fn keeps_sub_bass_and_upper_bass_balanced_through_trade() {
        let (frames, trade_at, trade_len) = (48_000, 16_000, 16_000);
        let silence = vec![0.0f32; frames];
        let style = Style::Blend {
            trade: Some((trade_at, trade_len)),
        };
        for hz in [30.0f32, 50.0, 100.0] {
            let signal = tone_wave(hz, frames, RATE, 0.0, 1.0);
            let incoming = mixed_left(&signal, &silence, style, RATE);
            let outgoing = mixed_left(&silence, &signal, style, RATE);
            let mid = trade_at + trade_len / 2;
            let in_mid = envelope(&incoming, hz, mid, |i| {
                equal_power(i as f32 / frames as f32).0
            });
            let out_mid = envelope(&outgoing, hz, mid, |i| {
                equal_power(i as f32 / frames as f32).1
            });
            let uncorrelated = (0.5 * (in_mid * in_mid + out_mid * out_mid)).sqrt();
            assert!(
                uncorrelated > 0.65 && uncorrelated < 0.80,
                "{hz} Hz mid balance: in={in_mid}, out={out_mid}"
            );
            let near_end = envelope(&incoming, hz, trade_at + trade_len * 19 / 20, |i| {
                equal_power(i as f32 / frames as f32).0
            });
            assert!(
                near_end > in_mid && near_end > 0.90,
                "{hz} Hz near-end dip: {near_end} vs {in_mid}"
            );
        }
    }

    #[test]
    fn keeps_the_bass_whole_on_the_deck_holding_it() {
        let (frames, trade_at, trade_len) = (48_000, 26_000, 2_400);
        let silence = vec![0.0f32; frames];
        let style = Style::Blend {
            trade: Some((trade_at, trade_len)),
        };
        let fade = |i: usize| equal_power(i as f32 / frames as f32);
        let out_low = mixed_left(
            &silence,
            &tone_wave(40.0, frames, RATE, 0.0, 1.0),
            style,
            RATE,
        );
        let in_low = mixed_left(
            &tone_wave(40.0, frames, RATE, 0.0, 1.0),
            &silence,
            style,
            RATE,
        );
        let out_mid = mixed_left(
            &silence,
            &tone_wave(2_000.0, frames, RATE, 0.0, 1.0),
            style,
            RATE,
        );
        for at in [6_000, 16_000, 24_000] {
            let level = envelope(&out_low, 40.0, at, |_| 1.0);
            assert!((level - 1.0).abs() < 0.05, "outgoing lows at {at}: {level}");
            let mid = envelope(&out_mid, 2_000.0, at, |i| fade(i).1);
            assert!((mid - 1.0).abs() < 0.02, "outgoing mids at {at}: {mid}");
        }
        for at in [30_000, 40_000, 47_000] {
            let level = envelope(&in_low, 40.0, at, |_| 1.0);
            assert!((level - 1.0).abs() < 0.05, "incoming lows at {at}: {level}");
        }
        // In-phase lows on both decks hold at unity right through the swap itself.
        let both = mixed_left(
            &tone_wave(40.0, frames, RATE, 0.0, 1.0),
            &tone_wave(40.0, frames, RATE, 0.0, 1.0),
            style,
            RATE,
        );
        let swap = envelope(&both, 40.0, trade_at + trade_len / 4, |_| 1.0);
        assert!((swap - 1.0).abs() < 0.05, "in-phase lows mid-swap: {swap}");
        // Loudness correction `old_gain` still scales outgoing bass rather than being lifted back out.
        let half_out = mixed_left_gain(
            &silence,
            &tone_wave(40.0, frames, RATE, 0.0, 1.0),
            style,
            RATE,
            0.5,
        );
        let scaled = envelope(&half_out, 40.0, 16_000, |_| 1.0);
        assert!((scaled - 0.5).abs() < 0.03, "old_gain preserved: {scaled}");
    }

    #[test]
    fn trades_bass_without_a_phase_cancellation_notch() {
        let (frames, trade_at, trade_len) = (48_000, 16_000, 16_000);
        let silence = vec![0.0f32; frames];
        let style = Style::Blend {
            trade: Some((trade_at, trade_len)),
        };
        let probes = [1.0 / 3.0, 0.387, 0.5, 0.613, 2.0 / 3.0];
        for hz in [80.0f32, 120.0, 160.0, 200.0, 250.0] {
            let signal = tone_wave(hz, frames, RATE, 0.0, 1.0);
            let incoming = mixed_left(&signal, &silence, style, RATE);
            let outgoing = mixed_left(&silence, &signal, style, RATE);
            let in_levels: Vec<f32> = probes
                .iter()
                .map(|&u| {
                    envelope(
                        &incoming,
                        hz,
                        trade_at + (trade_len as f64 * u) as usize,
                        |i| equal_power(i as f32 / frames as f32).0,
                    )
                })
                .collect();
            let out_levels: Vec<f32> = probes
                .iter()
                .map(|&u| {
                    envelope(
                        &outgoing,
                        hz,
                        trade_at + (trade_len as f64 * u) as usize,
                        |i| equal_power(i as f32 / frames as f32).1,
                    )
                })
                .collect();
            let floor = if hz >= 160.0 {
                0.65
            } else if hz >= 120.0 {
                0.30
            } else {
                0.05
            };
            assert!(
                in_levels.iter().all(|&v| v > floor),
                "incoming {hz} Hz notched: {in_levels:?}"
            );
            assert!(
                out_levels.iter().all(|&v| v > floor),
                "outgoing {hz} Hz notched: {out_levels:?}"
            );
            assert!(
                in_levels.windows(2).all(|w| w[1] >= w[0] - 0.02),
                "incoming {hz} Hz dipped: {in_levels:?}"
            );
            assert!(
                out_levels.windows(2).all(|w| w[1] <= w[0] + 0.02),
                "outgoing {hz} Hz bumped: {out_levels:?}"
            );
        }
    }

    #[test]
    fn sweeps_without_a_startup_click_at_high_rates() {
        for rate in [48_000u32, 96_000] {
            let frames = rate as usize;
            let signal = tone_wave(100.0, frames, rate, FRAC_PI_2, 1.0);
            let silence = vec![0.0f32; frames];
            let out = mixed_left(&silence, &signal, Style::Sweep { skew: false }, rate);
            assert!(
                (out[0] - signal[0]).abs() < 1e-6,
                "frame 0 starts dry at {rate} Hz"
            );
            let max_step = out[..256]
                .windows(2)
                .map(|w| (w[1] - w[0]).abs())
                .fold(0.0f32, f32::max);
            assert!(
                max_step < 0.05,
                "smooth entry ramp at {rate} Hz, max step {max_step}"
            );
        }
    }

    #[test]
    fn sweeps_without_a_phase_cancellation_notch() {
        let frames = 48_000;
        let silence = vec![0.0f32; frames];
        let in_points = [0.1, 0.2, 0.3, 0.4, 0.5, 0.56, 0.65];
        let out_points = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9];
        for hz in [80.0f32, 160.0, 400.0, 1_000.0, 4_000.0] {
            let signal = tone_wave(hz, frames, RATE, 0.0, 1.0);
            let incoming = mixed_left(&signal, &silence, Style::Sweep { skew: false }, RATE);
            let outgoing = mixed_left(&silence, &signal, Style::Sweep { skew: false }, RATE);
            let in_levels: Vec<f32> = in_points
                .iter()
                .map(|&p| {
                    envelope(&incoming, hz, (frames as f64 * p) as usize, |i| {
                        equal_power(i as f32 / frames as f32).0
                    })
                })
                .collect();
            let out_levels: Vec<f32> = out_points
                .iter()
                .map(|&p| {
                    envelope(&outgoing, hz, (frames as f64 * p) as usize, |i| {
                        equal_power(i as f32 / frames as f32).1
                    })
                })
                .collect();
            assert!(
                in_levels.windows(2).all(|w| w[1] >= w[0] - 0.03),
                "incoming {hz} Hz dipped: {in_levels:?}"
            );
            assert!(
                out_levels.windows(2).all(|w| w[1] <= w[0] + 0.03),
                "outgoing {hz} Hz bumped: {out_levels:?}"
            );
            assert!(
                *in_levels.last().unwrap() > 0.99 && out_levels[0] > 0.95,
                "{hz} Hz endpoints: in={in_levels:?}, out={out_levels:?}"
            );
        }
    }

    #[test]
    fn skewed_sweep_filters_during_audible_overlap() {
        let frames = 48_000;
        let silence = vec![0.0f32; frames];
        let skew_fade = |i: usize| equal_power((i as f32 / frames as f32 - 0.4) / 0.2);
        let low_tone = tone_wave(100.0, frames, RATE, 0.0, 1.0);
        let incoming = mixed_left(&low_tone, &silence, Style::Sweep { skew: true }, RATE);
        assert!(
            incoming[..19_190].iter().all(|&s| s == 0.0),
            "muted before overlap"
        );
        let early_in = envelope(&incoming, 100.0, (frames as f64 * 0.45) as usize, |i| {
            skew_fade(i).0
        });
        let late_in = envelope(&incoming, 100.0, (frames as f64 * 0.55) as usize, |i| {
            skew_fade(i).0
        });
        let open_in = envelope(&incoming, 100.0, (frames as f64 * 0.80) as usize, |i| {
            skew_fade(i).0
        });
        assert!(
            early_in < 0.15 && late_in > early_in && late_in < 0.5,
            "attenuated during overlap: {early_in}, {late_in}"
        );
        assert!(open_in > 0.99, "open past 0.76: {open_in}");
        let mid_tone = tone_wave(600.0, frames, RATE, 0.0, 1.0);
        let high_tone = tone_wave(4_000.0, frames, RATE, 0.0, 1.0);
        let outgoing_mid = mixed_left(&silence, &mid_tone, Style::Sweep { skew: true }, RATE);
        let outgoing_high = mixed_left(&silence, &high_tone, Style::Sweep { skew: true }, RATE);
        let mid_at_end = envelope(&outgoing_mid, 600.0, (frames as f64 * 0.55) as usize, |i| {
            skew_fade(i).1
        });
        let high_mid = envelope(
            &outgoing_high,
            4_000.0,
            (frames as f64 * 0.50) as usize,
            |i| skew_fade(i).1,
        );
        assert!(mid_at_end < 0.4, "600 Hz rolled off by 0.6: {mid_at_end}");
        assert!(high_mid < 0.01, "4 kHz rolled off by 0.5: {high_mid}");
        assert!(
            outgoing_mid[28_810..].iter().all(|&s| s == 0.0),
            "silent past 0.6"
        );
    }

    #[test]
    fn ducks_incoming_bass_during_the_first_echo_beat() {
        let beat = 12_000;
        let frames = 4 * beat;
        let kick = tone_wave(60.0, frames, RATE, 0.0, 1.0);
        let silence = vec![0.0f32; frames];
        let incoming = mixed_left(&kick, &silence, Style::Echo { beat }, RATE);
        let during_beat = envelope(&incoming, 60.0, beat * 3 / 4, |i| {
            equal_power(i as f32 / beat as f32).0
        });
        let after_open = envelope(&incoming, 60.0, beat * 2, |_| 1.0);
        assert!(
            during_beat < 0.25,
            "bass ducked during beat 1: {during_beat}"
        );
        assert!(after_open > 0.99, "bass open after beat 1.5: {after_open}");
    }

    // --- AutomixAnalyses v5 cache tests ---

    #[test]
    fn analyses_round_trip_version_check_and_modelled_refresh() {
        let tone = Tone {
            chroma: Tone::MAJOR,
            cents: 12.0,
        };
        let tail = analysed_with(
            &clicks(120.0, 0.0, 20.0),
            None,
            Some(Voice::Sung {
                first: 0.0,
                last: 48_000.0,
            }),
            Some(tone),
        );
        let mut kept = AutomixAnalyses {
            intro: Some(analysed_with(
                &clicks(120.0, 0.1, 12.0),
                None,
                Some(Voice::Unsung),
                None,
            )),
            tail: Some(TailAnalysis {
                end: tail.frames as u64,
                analysis: tail,
            }),
            ..Default::default()
        };
        let read: AutomixAnalyses =
            serde_json::from_str(&serde_json::to_string(&kept).unwrap()).unwrap();
        assert_eq!(read, kept);
        assert!(read.fresh(false).is_some());

        let old: AutomixAnalyses = serde_json::from_str(r#"{"version":0}"#).unwrap();
        assert!(old.fresh(false).is_none());
        let four: AutomixAnalyses = serde_json::from_str(r#"{"version":4}"#).unwrap();
        assert!(four.fresh(false).is_none());
        let two: AutomixAnalyses = serde_json::from_str(
            r#"{"version":2,"intro":{"frames":480000,"bass":false,"outro":0,"build":0,"endsLoud":true}}"#,
        )
        .unwrap();
        assert!(two.intro.as_ref().unwrap().voice.is_none() && two.fresh(false).is_none());

        let made = kept.fresh(true).unwrap();
        assert!(made.intro.is_none() && made.tail.is_none());
        kept.mark(Window::Tail, true);
        let fresh = kept.fresh(true).unwrap();
        assert!(fresh.intro.is_none() && fresh.tail == kept.tail);
        assert_eq!(kept.fresh(false).as_ref(), Some(&kept));
        let both_json = {
            let mut both = kept.clone();
            both.mark(Window::Intro, true);
            serde_json::to_string(&both).unwrap()
        };
        assert!(both_json.contains(r#""modelled":["intro","tail"]"#));
        let both_read: AutomixAnalyses = serde_json::from_str(&both_json).unwrap();
        assert!(both_read.fresh(true).unwrap().intro.is_some());
        assert!(both_read.fresh(true).unwrap().tail.is_some());
        let null_mod: AutomixAnalyses =
            serde_json::from_str(r#"{"version":5,"modelled":null}"#).unwrap();
        assert_eq!(null_mod, AutomixAnalyses::default());
        kept.mark(Window::Tail, false);
        assert!(kept.fresh(true).unwrap().tail.is_none());
    }

    #[test]
    fn merge_keeps_beat_modelled_windows_over_unmodelled_saves() {
        let mut older = AutomixAnalyses {
            intro: Some(analysed_with(
                &clicks(120.0, 0.1, 12.0),
                None,
                Some(Voice::Unsung),
                None,
            )),
            tail: Some(TailAnalysis {
                end: 960_000,
                analysis: analysed_with(&clicks(120.0, 0.0, 20.0), None, Some(Voice::Unsung), None),
            }),
            ..Default::default()
        };
        older.mark(Window::Intro, true);
        older.mark(Window::Tail, true);

        let unmodelled = AutomixAnalyses {
            tail: Some(TailAnalysis {
                end: 99_999,
                analysis: analysed_with(&clicks(100.0, 0.0, 10.0), None, Some(Voice::Unsung), None),
            }),
            ..Default::default()
        };
        let merged = unmodelled.merged(&older);
        assert_eq!(merged.tail, older.tail);
        assert_eq!(merged.intro, older.intro);
        let fresh = merged.fresh(true).unwrap();
        assert_eq!(fresh.tail, older.tail);
        assert_eq!(fresh.intro, older.intro);
    }

    #[test]
    fn meter_add_mono_matches_across_arbitrary_chunk_splits() {
        let mut rng = white(0x5eed);
        let samples: Vec<f32> = (0..1_000).map(|_| rng()).collect();

        let mut whole = Meter::new(RATE, samples.len(), 1.0);
        whole.add_mono(&[]);
        whole.add_mono(&samples);

        let mut chunked = Meter::new(RATE, samples.len(), 1.0);
        let mut at = 0;
        for step in [0, 1, 7, 119, 120, 121, 333, 500] {
            let end = (at + step).min(samples.len());
            chunked.add_mono(&samples[at..end]);
            at = end;
        }
        chunked.add_mono(&samples[at..]);

        assert_eq!(chunked.frames, whole.frames);
        assert_eq!(chunked.in_hop, whole.in_hop);
        assert_eq!(chunked.all, whole.all);
        assert_eq!(chunked.low, whole.low);
        assert_eq!(chunked.high, whole.high);
    }
}
