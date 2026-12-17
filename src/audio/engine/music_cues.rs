//! Per-tenth-of-a-second musical cues, phase-safe vocal audio buffers, and window sample capture.

use std::{
    borrow::Cow,
    cmp::Ordering,
    ops::{Range, RangeInclusive},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};

use super::{automix::Voice, beat_mel::Resampler};

/// Sample rates accepted directly by the vocal models; others resample to 44.1 kHz.
pub(super) const MUSIC_RATES: RangeInclusive<f64> = 22_050.0..=48_000.0;

/// Confidence and richness tier for persisted `MusicCues`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum CueDetail {
    // Keep the original wire byte values for persisted cues.
    Singing = 0,
    Instruments = 1,
    Phrases = 2,
    Provisional = 3,
}

impl CueDetail {
    const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Singing),
            1 => Some(Self::Instruments),
            2 => Some(Self::Phrases),
            3 => Some(Self::Provisional),
            _ => None,
        }
    }

    const fn rank(self) -> u8 {
        match self {
            Self::Provisional => 0,
            Self::Singing => 1,
            Self::Instruments => 2,
            Self::Phrases => 3,
        }
    }
}

impl Ord for CueDetail {
    fn cmp(&self, other: &Self) -> Ordering {
        self.rank().cmp(&other.rank())
    }
}

impl PartialOrd for CueDetail {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// One byte per tenth of a second, keeping timings in song time across sample rates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MusicCues {
    pub detail: CueDetail,
    marks: Vec<u8>,
}

impl MusicCues {
    pub const TICKS: f64 = 10.0;
    pub const MAX_SECONDS: f64 = super::AUTOMIX_TAIL_SECS + crate::audio::SILENCE_TRIM_SECS;

    const SUNG: u8 = 1;
    const BASS: u8 = 2;
    const DRUMS: u8 = 4;
    const PHRASE: u8 = 8;
    const PICKUP: u8 = 16;

    /// Builds cues from explicit vocal, bass, drum, and phrase ranges in seconds.
    #[cfg(test)]
    pub fn from_ranges(
        seconds: f64,
        vocals: &[Range<f64>],
        bass: &[Range<f64>],
        drums: &[Range<f64>],
        phrases: &[f64],
        detail: CueDetail,
        confident_opening: bool,
    ) -> Option<Self> {
        if !seconds.is_finite() || seconds <= 0.0 || seconds > Self::MAX_SECONDS {
            return None;
        }
        let len = (seconds * Self::TICKS).ceil() as usize;
        let mut flags = vec![0u8; len];
        Self::mark(vocals, Self::SUNG, &mut flags, 0.0);
        if confident_opening && detail > CueDetail::Singing && Self::starts_sung(&flags) {
            flags[0] |= Self::PICKUP;
        }
        Self::mark(bass, Self::BASS, &mut flags, 0.0);
        Self::mark(drums, Self::DRUMS, &mut flags, 0.0);
        for &point in phrases {
            if point > 0.0 && point < seconds {
                let tick = (point * Self::TICKS).round() as usize;
                if tick < flags.len() {
                    flags[tick] |= Self::PHRASE;
                }
            }
        }
        Some(Self {
            detail,
            marks: flags,
        })
    }

    /// Gives each sung tick one spare tick on either side so fades don't clip word edges.
    pub fn from_singing(singing: &[bool], provisional: bool) -> Option<Self> {
        let max_ticks = (Self::MAX_SECONDS * Self::TICKS) as usize;
        if singing.is_empty() || singing.len() > max_ticks {
            return None;
        }
        let mut marks = Vec::with_capacity(singing.len());
        for i in 0..singing.len() {
            let active = singing[i]
                || (i > 0 && singing[i - 1])
                || (i + 1 < singing.len() && singing[i + 1]);
            marks.push(if active { Self::SUNG } else { 0 });
        }
        Some(Self {
            detail: if provisional {
                CueDetail::Provisional
            } else {
                CueDetail::Singing
            },
            marks,
        })
    }

    // Subtracting a song offset can nudge an exact boundary across a tick edge.
    fn tick(time: f64) -> f64 {
        let value = time * Self::TICKS;
        let rounded = value.round();
        if (value - rounded).abs() < 1e-8 {
            rounded
        } else {
            value
        }
    }

    fn mark(ranges: &[Range<f64>], bit: u8, flags: &mut [u8], origin: f64) {
        let limit = flags.len() as f64;
        for span in ranges {
            if !(span.start.is_finite() && span.end.is_finite() && span.start < span.end) {
                continue;
            }
            let start = Self::tick(span.start - origin);
            let end = Self::tick(span.end - origin);
            if start >= limit || end <= 0.0 {
                continue;
            }
            let lo = start.max(0.0) as usize;
            let hi = end.ceil().min(limit) as usize;
            for slot in &mut flags[lo..hi] {
                *slot |= bit;
            }
        }
    }

    // Ignores isolated detections padded by a tick on either side.
    fn starts_sung(marks: &[u8]) -> bool {
        if marks.len() < 4 {
            return false;
        }
        let start = usize::from(marks[0] & Self::SUNG == 0);
        marks.len() >= start + 4 && marks[start..start + 4].iter().all(|&m| m & Self::SUNG != 0)
    }

    /// First and last sung sample frame within `frames` at `rate`, or `Voice::Unsung`.
    pub fn voice(&self, rate: f64, frames: usize) -> Voice {
        let Some(first) = self.marks.iter().position(|&m| m & Self::SUNG != 0) else {
            return Voice::Unsung;
        };
        let last = self
            .marks
            .iter()
            .rposition(|&m| m & Self::SUNG != 0)
            .unwrap_or(first);
        Voice::Sung {
            first: first as f64 * rate / Self::TICKS,
            last: ((last + 1) as f64 * rate / Self::TICKS).min(frames as f64),
        }
    }

    fn has(&self, bit: u8, at_seconds: f64) -> bool {
        let tick = at_seconds * Self::TICKS;
        if !(0.0..self.marks.len() as f64).contains(&tick) {
            return false;
        }
        self.marks[tick as usize] & bit != 0
    }

    pub fn bass(&self, at_seconds: f64) -> bool {
        self.has(Self::BASS, at_seconds)
    }

    pub fn drums(&self, at_seconds: f64) -> bool {
        self.has(Self::DRUMS, at_seconds)
    }

    pub fn opens_with_singing(&self) -> bool {
        if self.detail == CueDetail::Singing {
            Self::starts_sung(&self.marks)
        } else {
            self.detail > CueDetail::Singing && self.marks[0] & Self::PICKUP != 0
        }
    }

    pub fn has_phrases(&self) -> bool {
        self.detail == CueDetail::Phrases && self.marks.iter().any(|&m| m & Self::PHRASE != 0)
    }

    /// Expands sung ticks (optionally merged with live lyric spans) into frame ranges.
    pub fn vocals(
        &self,
        rate: f64,
        frames: usize,
        lyrics: Option<&[Range<f64>]>,
        origin: f64,
    ) -> Vec<Range<f64>> {
        // Lyric offsets can shift during playback, so merge without mutating persisted marks.
        let mut owned;
        let marks: &[u8] = if let Some(lyrics) = lyrics {
            owned = self.marks.clone();
            Self::mark(lyrics, Self::SUNG, &mut owned, origin);
            &owned
        } else {
            &self.marks
        };
        let mut spans = Vec::new();
        let mut i = 0;
        let max_frames = frames as f64;
        while i < marks.len() {
            if marks[i] & Self::SUNG == 0 {
                i += 1;
                continue;
            }
            let start = i as f64 * rate / Self::TICKS;
            i += 1;
            while i < marks.len() && marks[i] & Self::SUNG != 0 {
                i += 1;
            }
            let end = (i as f64 * rate / Self::TICKS).min(max_frames);
            if start < end {
                spans.push(start..end);
            }
        }
        spans
    }

    pub fn phrase(&self, near_seconds: f64, tolerance: f64) -> bool {
        if self.detail != CueDetail::Phrases
            || !near_seconds.is_finite()
            || !tolerance.is_finite()
            || tolerance < 0.0
            || self.marks.is_empty()
        {
            return false;
        }
        let low = Self::tick(near_seconds - tolerance).max(0.0).ceil();
        let high = Self::tick(near_seconds + tolerance).min((self.marks.len() - 1) as f64);
        if low > high {
            return false;
        }
        self.marks[low as usize..=high as usize]
            .iter()
            .any(|&m| m & Self::PHRASE != 0)
    }
}

impl Serialize for MusicCues {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut bytes = Vec::with_capacity(self.marks.len() + 1);
        bytes.push(self.detail as u8);
        bytes.extend_from_slice(&self.marks);
        serializer.serialize_str(&BASE64.encode(&bytes))
    }
}

impl<'de> Deserialize<'de> for MusicCues {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let encoded = String::deserialize(deserializer)?;
        let bytes = BASE64
            .decode(encoded.as_bytes())
            .map_err(|_| D::Error::custom("invalid music cues base64"))?;
        let max_len = (Self::MAX_SECONDS * Self::TICKS) as usize + 1;
        if bytes.len() <= 1 || bytes.len() > max_len {
            return Err(D::Error::custom("music cues length out of bounds"));
        }
        let detail = CueDetail::from_byte(bytes[0])
            .ok_or_else(|| D::Error::custom("unknown music cues detail"))?;
        if bytes[1] > 31 || bytes[2..].iter().any(|&b| b > 15) {
            return Err(D::Error::custom("invalid music cues bit flags"));
        }
        let marks = bytes[1..].to_vec();
        if marks[0] & Self::PICKUP != 0
            && (detail <= CueDetail::Singing || !Self::starts_sung(&marks))
        {
            return Err(D::Error::custom("invalid vocal pickup flag"));
        }
        Ok(Self { detail, marks })
    }
}

/// Mono mid and optional half-difference side audio for vocal detection and refinement.
pub(super) struct VocalAudio {
    pub mono: Vec<f32>,
    /// Add to `mono` for left and subtract from `mono` for right.
    pub side: Option<Vec<f32>>,
    pub rate: f64,
}

impl VocalAudio {
    /// Uses `left` when a phase-inverted stereo downmix cancels to silence.
    pub(super) fn audible_mix<'a>(mono: &'a [f32], left: &'a [f32]) -> &'a [f32] {
        if Self::is_quiet(mono) { left } else { mono }
    }

    /// True if empty or every sample is finite and below `-120 dBFS`.
    pub(super) fn is_quiet(samples: &[f32]) -> bool {
        // Explicit `is_finite` rejects NaN and infinities even under fast-math transforms.
        samples.iter().all(|&s| s.is_finite() && s.abs() < 1e-6)
    }

    /// True if non-empty and finite energy (rejects NaN, infinity, and overflow).
    pub(super) fn is_valid(samples: &[f32]) -> bool {
        if samples.is_empty() {
            return false;
        }
        let mut energy = 0.0f32;
        for &s in samples {
            energy += s * s;
        }
        energy.is_finite()
    }

    /// Substitutes `side` in any 1,024-sample block where opposite channels cancel in `mono`.
    pub(super) fn detection_mix(&self) -> Cow<'_, [f32]> {
        let Some(side) = self.side.as_deref().filter(|s| s.len() == self.mono.len()) else {
            return Cow::Borrowed(&self.mono);
        };
        if Self::is_quiet(&self.mono) {
            return Cow::Borrowed(side);
        }
        let mut owned: Option<Vec<f32>> = None;
        let mut start = 0;
        while start < self.mono.len() {
            let end = (start + 1_024).min(self.mono.len());
            if Self::is_quiet(&self.mono[start..end]) && !Self::is_quiet(&side[start..end]) {
                let mix = owned.get_or_insert_with(|| self.mono.clone());
                mix[start..end].copy_from_slice(&side[start..end]);
            }
            start = end;
        }
        match owned {
            Some(mix) => Cow::Owned(mix),
            None => Cow::Borrowed(&self.mono),
        }
    }
}

struct SampleChannel {
    resampler: Option<Resampler>,
    capacity: usize,
    samples: Vec<f32>,
}

impl SampleChannel {
    fn new(from: f64, to: f64, capacity: usize) -> Option<Self> {
        let resampler = if (from - to).abs() < 1e-9 {
            None
        } else {
            Some(Resampler::new(from, to)?)
        };
        Some(Self {
            resampler,
            capacity,
            samples: Vec::with_capacity(capacity),
        })
    }

    fn append(samples: &mut Vec<f32>, capacity: usize, input: &[f32]) {
        let taken = input.len().min(capacity.saturating_sub(samples.len()));
        if taken > 0 {
            samples.extend_from_slice(&input[..taken]);
        }
    }

    fn add(&mut self, input: &[f32]) {
        let capacity = self.capacity;
        let samples = &mut self.samples;
        if let Some(resampler) = &mut self.resampler {
            resampler.add(input, |chunk| Self::append(samples, capacity, chunk));
        } else {
            Self::append(samples, capacity, input);
        }
    }

    fn finish(mut self, limit: usize) -> Option<Vec<f32>> {
        let capacity = self.capacity;
        let samples = &mut self.samples;
        if let Some(resampler) = &mut self.resampler {
            resampler.finish(|chunk| Self::append(samples, capacity, chunk));
        }
        // Tail scans can run a few seconds past the last audible frame.
        if self.samples.len() > limit {
            self.samples.truncate(limit);
        }
        if self.samples.is_empty() || self.samples.len() + 1 < limit {
            return None;
        }
        Some(self.samples)
    }
}

/// Captures decoded mono (and optional side) audio, keeping ordinary rates native.
pub(super) struct MusicSamples {
    mono: SampleChannel,
    side: Option<SampleChannel>,
    rate: f64,
    scale: f64,
    source_frames: usize,
}

impl MusicSamples {
    pub(super) fn new(rate: f64, frames: usize, stereo: bool) -> Option<Self> {
        if !rate.is_finite()
            || rate <= 0.0
            || frames == 0
            || frames as f64 / rate > MusicCues::MAX_SECONDS
        {
            return None;
        }
        let target = if MUSIC_RATES.contains(&rate) {
            rate
        } else {
            44_100.0
        };
        let scale = target / rate;
        let capacity = (frames as f64 * scale).ceil() as usize;
        let mono = SampleChannel::new(rate, target, capacity)?;
        let side = if stereo {
            Some(SampleChannel::new(rate, target, capacity)?)
        } else {
            None
        };
        Some(Self {
            mono,
            side,
            rate: target,
            scale,
            source_frames: frames,
        })
    }

    pub(super) fn add(&mut self, samples: &[f32], audible: Option<&[f32]>) {
        if samples.is_empty() {
            return;
        }
        // Preserve the true mid channel when retaining stereo side for refinement.
        let src = if self.side.is_none() {
            audible.unwrap_or(samples)
        } else {
            samples
        };
        self.mono.add(src);
    }

    /// Reuses `mono_scratch` in place for `left - mono` (half the stereo difference).
    pub(super) fn add_side(&mut self, left: &[f32], mono_scratch: &mut [f32]) {
        let Some(side) = &mut self.side else {
            return;
        };
        let count = left.len().min(mono_scratch.len());
        if count == 0 {
            return;
        }
        for (m, &l) in mono_scratch[..count].iter_mut().zip(&left[..count]) {
            *m = l - *m;
        }
        side.add(&mono_scratch[..count]);
    }

    pub(super) fn finish(self, frames: usize) -> Option<VocalAudio> {
        if frames == 0 || frames > self.source_frames {
            return None;
        }
        let limit = (frames as f64 * self.scale).round() as usize;
        let mono = self.mono.finish(limit)?;
        let side = self
            .side
            .and_then(|channel| channel.finish(limit))
            .filter(|s| s.len() == mono.len());
        Some(VocalAudio {
            mono,
            side,
            rate: self.rate,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detail_ordering_puts_provisional_below_singing_while_preserving_wire_bytes() {
        assert_eq!(CueDetail::Singing as u8, 0);
        assert_eq!(CueDetail::Instruments as u8, 1);
        assert_eq!(CueDetail::Phrases as u8, 2);
        assert_eq!(CueDetail::Provisional as u8, 3);
        assert!(CueDetail::Provisional < CueDetail::Singing);
        assert!(CueDetail::Singing < CueDetail::Instruments);
        assert!(CueDetail::Instruments < CueDetail::Phrases);
    }

    #[test]
    fn music_cues_from_singing_dilates_by_one_tick_and_tracks_opening() {
        let mut singing = vec![false; 20];
        singing[5] = true;
        let cues = MusicCues::from_singing(&singing, false).unwrap();
        assert_eq!(cues.detail, CueDetail::Singing);
        assert!(!cues.opens_with_singing());
        assert_eq!(
            cues.vocals(10.0, 20, None, 0.0),
            vec![4.0..7.0],
            "single tick dilates to 4..7"
        );
        assert_eq!(
            cues.voice(10.0, 20),
            Voice::Sung {
                first: 4.0,
                last: 7.0
            }
        );

        // Isolated opening tick dilates to only 2 ticks, not 4, so opens_with_singing stays false.
        let mut isolated = vec![false; 10];
        isolated[0] = true;
        assert!(
            !MusicCues::from_singing(&isolated, false)
                .unwrap()
                .opens_with_singing()
        );

        // Sustained opening singing (4+ dilated ticks starting at tick 0 or 1) opens with singing.
        let mut sustained = vec![false; 10];
        sustained[1] = true;
        sustained[2] = true;
        assert!(
            MusicCues::from_singing(&sustained, false)
                .unwrap()
                .opens_with_singing()
        );
        assert!(
            !MusicCues::from_singing(&sustained, true)
                .unwrap()
                .opens_with_singing()
        );
    }

    #[test]
    fn music_cues_ranges_phrases_instruments_and_serde_round_trip() {
        let cues = MusicCues::from_ranges(
            10.0,
            &[0.0..0.5, 4.0..5.0],
            &[1.0..2.5],
            &[2.0..3.0],
            &[3.2, 8.0],
            CueDetail::Phrases,
            true,
        )
        .unwrap();
        assert!(cues.opens_with_singing());
        assert!(cues.has_phrases());
        assert!(cues.bass(1.5));
        assert!(!cues.bass(0.5));
        assert!(cues.drums(2.2));
        assert!(!cues.drums(3.5));
        assert!(cues.phrase(3.2, 0.0));
        assert!(cues.phrase(3.0, 0.25));
        assert!(!cues.phrase(5.0, 0.5));

        let json = serde_json::to_string(&cues).unwrap();
        let decoded: MusicCues = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, cues);

        // Live lyrics merge with cues relative to `origin` without mutating stored marks.
        let merged = cues.vocals(10.0, 100, Some(&[17.0..18.0]), 10.0);
        assert_eq!(merged, vec![0.0..5.0, 40.0..50.0, 70.0..80.0]);
    }

    #[test]
    fn music_cues_serde_rejects_malformed_payloads() {
        let reject = |raw: &[u8]| {
            let json = serde_json::to_string(&BASE64.encode(raw)).unwrap();
            assert!(
                serde_json::from_str::<MusicCues>(&json).is_err(),
                "expected rejection for {raw:?}"
            );
        };
        reject(&[]);
        reject(&[0]);
        reject(&[4, 0]);
        reject(&[0, 32]);
        reject(&[0, 0, 16]);
        // Pickup flag is invalid on Singing detail or without 4 opening sung ticks.
        reject(&[CueDetail::Singing as u8, 17, 1, 1, 1]);
        reject(&[CueDetail::Phrases as u8, 17, 1, 0, 0]);
        // Over max length (340 ticks + 1 detail byte).
        let mut huge = vec![0u8; 342];
        huge[0] = CueDetail::Singing as u8;
        reject(&huge);
    }

    #[test]
    fn vocal_audio_quiet_valid_and_phase_cancellation() {
        assert!(VocalAudio::is_quiet(&[]));
        assert!(VocalAudio::is_quiet(&[0.0; 64]));
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert!(!VocalAudio::is_quiet(&[0.0, bad, 0.0]));
            assert!(!VocalAudio::is_valid(&[0.0, bad, 0.0]));
        }
        assert!(!VocalAudio::is_valid(&[]));
        assert!(VocalAudio::is_valid(&[0.2, -0.5]));

        let left = vec![0.5f32; 1_024];
        let silence = vec![0.0f32; 1_024];
        assert_eq!(VocalAudio::audible_mix(&silence, &left), left.as_slice());
        assert_eq!(VocalAudio::audible_mix(&left, &silence), left.as_slice());

        let mut mono = left.clone();
        mono.extend_from_slice(&silence);
        let mut side = silence.clone();
        side.extend_from_slice(&left);
        let audio = VocalAudio {
            mono: mono.clone(),
            side: Some(side.clone()),
            rate: 48_000.0,
        };
        let mixed = audio.detection_mix();
        assert_eq!(&*mixed, &[0.5f32; 2_048]);
        assert_eq!(audio.mono, mono);
        assert_eq!(audio.side.as_deref(), Some(side.as_slice()));
    }

    #[test]
    fn music_samples_trims_both_channels_and_rejects_invalid_inputs() {
        for rate in [8_000usize, 22_050, 44_100, 48_000, 96_000] {
            let mut samples = MusicSamples::new(rate as f64, 2 * rate, true).unwrap();
            let left = vec![0.625f32; 2 * rate];
            let mut scratch = vec![0.0f32; 1_001];
            for chunk in left.chunks(1_001) {
                let n = chunk.len();
                scratch[..n].fill(0.25);
                samples.add(&scratch[..n], None);
                samples.add_side(chunk, &mut scratch[..n]);
            }
            let audio = samples.finish(rate).unwrap();
            let side = audio.side.as_deref().unwrap();
            let want_rate = if MUSIC_RATES.contains(&(rate as f64)) {
                rate as f64
            } else {
                44_100.0
            };
            assert_eq!(audio.rate, want_rate);
            assert_eq!(audio.mono.len(), want_rate as usize);
            assert_eq!(side.len(), audio.mono.len());
            let mid = audio.mono.len() / 2;
            assert!((audio.mono[mid] + side[mid] - 0.625).abs() < 1e-3);
            assert!((audio.mono[mid] - side[mid] + 0.125).abs() < 1e-3);
        }

        assert!(MusicSamples::new(f64::NAN, 1, false).is_none());
        assert!(MusicSamples::new(48_000.0, 35 * 48_000, true).is_none());
        let mut samples = MusicSamples::new(48_000.0, 4, true).unwrap();
        let mut mix = [1.0f32, 2.0, 3.0, 4.0, 5.0];
        let left = [1.0f32, 1.0, 1.0];
        samples.add(&mix, None);
        samples.add_side(&left, &mut mix[..3]);
        assert!(samples.finish(usize::MAX).is_none());

        let mut incomplete_side = MusicSamples::new(48_000.0, 4, true).unwrap();
        let mut mix = [1.0f32, 2.0, 3.0, 4.0];
        incomplete_side.add(&mix, None);
        incomplete_side.add_side(&[1.0, 1.0], &mut mix[..2]);
        let audio = incomplete_side.finish(4).unwrap();
        assert_eq!(audio.mono, [1.0, 2.0, 3.0, 4.0]);
        assert!(audio.side.is_none());
    }
}
