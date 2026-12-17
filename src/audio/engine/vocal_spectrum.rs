//! STFT / Kaldi log-mel feature extraction, two-pass vocal activity fusion, and `SingingReader`.

use std::{
    f64::consts::TAU,
    sync::{
        Arc, LazyLock, Mutex, PoisonError, TryLockError,
        atomic::{AtomicBool, Ordering, fence},
    },
    time::{Duration, Instant},
};

use super::{
    beat_mel::Resampler,
    fft::RealFft,
    music_cues::{CueDetail, MUSIC_RATES, MusicCues, VocalAudio},
};

pub(crate) const EVENTS_BANDS: usize = 128;
pub(crate) const EVENTS_FRAMES: usize = 1_000;
pub(crate) const EVENTS_OUTPUT: usize = 250;
pub(crate) const VOCALS_BINS: usize = 1_487;
pub(crate) const VOCALS_FRAMES: usize = 1_292;
pub(crate) const VOCALS_OUTPUT: usize = 1_292;

/// Identifies which local vocal neural model a spectrum targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum VocalModelKind {
    Events,
    Vocals,
}

impl VocalModelKind {
    pub(super) const fn rate(self) -> usize {
        match self {
            Self::Events => 16_000,
            Self::Vocals => 44_100,
        }
    }

    pub(super) const fn length(self) -> usize {
        match self {
            Self::Events => 160_000,
            Self::Vocals => 1_323_000,
        }
    }

    pub(super) const fn hop(self) -> usize {
        match self {
            Self::Events => 160,
            Self::Vocals => 1_024,
        }
    }

    pub(super) const fn input_len(self) -> usize {
        match self {
            Self::Events => EVENTS_BANDS * EVENTS_FRAMES,
            Self::Vocals => VOCALS_FRAMES * (2 * VOCALS_BINS),
        }
    }

    const fn fft_len(self) -> usize {
        match self {
            Self::Events => 512,
            Self::Vocals => 4_096,
        }
    }
}

/// Errors produced while validating audio or running local vocal models.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum VocalError {
    InvalidAudio,
    Unavailable,
    Cancelled,
}

/// Runs neural vocal event detection and optional stereo vocal separation refinement.
pub trait VocalTracking: Send + Sync {
    fn has_refinement(&self) -> bool;
    fn predict_events(&self, spectrum: &[f32], cancel: &AtomicBool) -> Result<Vec<f32>, String>;
    fn predict_vocals(&self, spectrum: &[f32], cancel: &AtomicBool) -> Result<Vec<f32>, String>;
    fn unload(&self) {}
    fn retire_and_unload(&self) {
        self.unload();
    }
    fn unload_if_idle(
        &self,
        _now: Instant,
        _events_idle: Duration,
        _vocals_idle: Duration,
    ) -> Option<Duration> {
        None
    }
}

struct FilterBank {
    bins: [usize; EVENTS_BANDS],
    counts: [usize; EVENTS_BANDS],
    offsets: [usize; EVENTS_BANDS],
    weights: Vec<f32>,
}

// Kaldi triangular mel filters on 16 kHz / 512-FFT up to 7 kHz; each bin hits at most two bands.
static KALDI_FILTERS: LazyLock<FilterBank> = LazyLock::new(|| {
    let mut covered: [Vec<(usize, f32)>; EVENTS_BANDS] = std::array::from_fn(|_| Vec::new());
    let step = (7_000.0_f64 / 700.0).ln_1p() / (EVENTS_BANDS + 1) as f64;
    for bin in 1..256 {
        let hz = bin as f64 * 16_000.0 / 512.0;
        let position = (hz / 700.0).ln_1p() / step;
        let left = position as isize;
        let fraction = (position - left as f64) as f32;
        if left >= 1 && ((left - 1) as usize) < EVENTS_BANDS {
            covered[(left - 1) as usize].push((bin, 1.0 - fraction));
        }
        if left >= 0 && (left as usize) < EVENTS_BANDS {
            covered[left as usize].push((bin, fraction));
        }
    }
    let mut bins = [0usize; EVENTS_BANDS];
    let mut counts = [0usize; EVENTS_BANDS];
    let mut offsets = [0usize; EVENTS_BANDS];
    let mut weights = Vec::new();
    for (band, items) in covered.iter().enumerate() {
        bins[band] = items.first().map_or(0, |&(b, _)| b);
        counts[band] = items.len();
        offsets[band] = weights.len();
        weights.extend(items.iter().map(|&(_, w)| w));
    }
    FilterBank {
        bins,
        counts,
        offsets,
        weights,
    }
});

static EVENTS_WINDOW: LazyLock<[f32; 512]> = LazyLock::new(|| {
    let mut window = [0.0f32; 512];
    let width = 400usize;
    let pad = (512 - width) / 2;
    let period = (width - 1) as f64;
    for i in 0..width {
        window[pad + i] = (0.5 - 0.5 * (TAU * i as f64 / period).cos()) as f32;
    }
    window
});

static VOCALS_WINDOW: LazyLock<[f32; 4_096]> = LazyLock::new(|| {
    let mut window = [0.0f32; 4_096];
    let period = 4_096.0_f64;
    for (i, slot) in window.iter_mut().enumerate() {
        *slot = (0.5 - 0.5 * (TAU * i as f64 / period).cos()) as f32;
    }
    window
});

/// Reusable STFT scratch buffers for either `LilyEvents` or `LilyVocals`.
pub(super) struct VocalSpectrum {
    kind: VocalModelKind,
    fft: &'static RealFft,
    frame: Vec<f32>,
    real: Vec<f32>,
    imag: Vec<f32>,
    power: Vec<f32>,
}

impl VocalSpectrum {
    pub(super) fn new(kind: VocalModelKind) -> Self {
        let len = kind.fft_len();
        let half = len / 2;
        Self {
            kind,
            fft: RealFft::shared(len),
            frame: vec![0.0; len],
            real: vec![0.0; half],
            imag: vec![0.0; half],
            power: if kind == VocalModelKind::Events {
                vec![0.0; half]
            } else {
                Vec::new()
            },
        }
    }

    /// Writes the feature tensor for `samples[start..]` into `out` (`[128, 1000]` or `[1292, 2974]`).
    pub(super) fn fill(
        &mut self,
        samples: &[f32],
        start: usize,
        channel: usize,
        out: &mut [f32],
        mono: bool,
        cancel: &AtomicBool,
    ) -> Result<(), VocalError> {
        if cancel.load(Ordering::Relaxed) {
            return Err(VocalError::Cancelled);
        }
        let events = self.kind == VocalModelKind::Events;
        let max_channels = if events { 1 } else { 2 };
        if start > samples.len()
            || channel >= max_channels
            || (mono && (events || channel != 0))
            || out.len() != self.kind.input_len()
        {
            return Err(VocalError::InvalidAudio);
        }

        let length = self.kind.length();
        let hop = self.kind.hop();
        let fft_len = self.kind.fft_len();
        let half = fft_len / 2;
        let frames = if events { EVENTS_FRAMES } else { VOCALS_FRAMES };
        let columns = if events {
            EVENTS_FRAMES
        } else {
            2 * VOCALS_BINS
        };
        let end = start + length.min(samples.len() - start);
        let segment = &samples[start..end];

        for t in 0..frames {
            if t & 31 == 0 && cancel.load(Ordering::Relaxed) {
                return Err(VocalError::Cancelled);
            }
            let first = (t * hop) as isize - half as isize;
            if first >= segment.len() as isize {
                if events {
                    for band in 0..EVENTS_BANDS {
                        out[band * EVENTS_FRAMES + t] = 0.0;
                    }
                } else {
                    let row = t * columns + channel * VOCALS_BINS;
                    let width = if mono { columns } else { VOCALS_BINS };
                    out[row..row + width].fill(0.0);
                }
                continue;
            }
            self.prepare(segment, first, length);
            self.fft
                .forward(&self.frame, &mut self.real, &mut self.imag);
            // Both models drop Nyquist, which `RealFft` packs into `imag[0]`.
            self.imag[0] = 0.0;
            if events {
                for k in 0..half {
                    let (r, i) = (self.real[k], self.imag[k]);
                    self.power[k] = r * r + i * i;
                }
                let filters = &*KALDI_FILTERS;
                for band in 0..EVENTS_BANDS {
                    let bin = filters.bins[band];
                    let count = filters.counts[band];
                    let offset = filters.offsets[band];
                    let mut sum = 0.0f32;
                    for (&p, &w) in self.power[bin..bin + count]
                        .iter()
                        .zip(&filters.weights[offset..offset + count])
                    {
                        sum += p * w;
                    }
                    out[band * EVENTS_FRAMES + t] = sum;
                }
            } else {
                let row = t * columns + channel * VOCALS_BINS;
                let dst = &mut out[row..row + VOCALS_BINS];
                for ((slot, &r), &i) in dst.iter_mut().zip(&self.real).zip(&self.imag) {
                    *slot = (r * r + i * i).sqrt();
                }
                if mono {
                    out.copy_within(row..row + VOCALS_BINS, row + VOCALS_BINS);
                }
            }
        }
        if events {
            for v in out.iter_mut() {
                *v = 0.2 * v.max(1e-7).ln() + 0.9;
            }
        }
        Ok(())
    }

    fn prepare(&mut self, segment: &[f32], first: isize, length: usize) {
        let events = self.kind == VocalModelKind::Events;
        let window: &[f32] = if events {
            &*EVENTS_WINDOW
        } else {
            &*VOCALS_WINDOW
        };
        let win_len = window.len();
        if first >= 0 && first as usize + win_len + usize::from(events) <= segment.len() {
            let base = first as usize;
            if events {
                // Symmetric 400-sample Hann is zero in the 56-sample margins.
                self.frame[..56].fill(0.0);
                self.frame[456..512].fill(0.0);
                for j in 56..456 {
                    self.frame[j] = window[j] * (segment[base + j + 1] - 0.97 * segment[base + j]);
                }
            } else {
                for ((dst, &s), &w) in self
                    .frame
                    .iter_mut()
                    .zip(&segment[base..base + win_len])
                    .zip(window)
                {
                    *dst = s * w;
                }
            }
            return;
        }
        // Pre-emphasis follows zero padding and shortens the signal by one before reflection.
        let last = (length - if events { 2 } else { 1 }) as isize;
        for (j, (dst, &w)) in self.frame.iter_mut().zip(window).enumerate() {
            if w == 0.0 {
                *dst = 0.0;
                continue;
            }
            let position = (first + j as isize).abs();
            let i = if position > last {
                (2 * last - position) as usize
            } else {
                position as usize
            };
            let sample = segment.get(i).copied().unwrap_or(0.0);
            if events {
                let next = segment.get(i + 1).copied().unwrap_or(0.0);
                *dst = w * (next - 0.97 * sample);
            } else {
                *dst = w * sample;
            }
        }
    }
}

/// Fuses 25 Hz event scores and optional ~43 Hz vocal energy ratios onto 10 Hz `MusicCues`.
pub(super) struct VocalActivity {
    events: Vec<f32>,
    offset: f64,
    seconds: f64,
    needs_vocals: bool,
}

impl VocalActivity {
    pub(super) fn new(events: &[f32], seconds: f64) -> Result<Self, VocalError> {
        if !seconds.is_finite()
            || !(1.0..=MusicCues::MAX_SECONDS).contains(&seconds)
            || events.is_empty()
        {
            return Err(VocalError::InvalidAudio);
        }
        let count = (seconds * MusicCues::TICKS).ceil() as usize;
        let smoothed = Self::smooth(events, count, 25.0, 10);
        let peak = smoothed.iter().copied().fold(0.0f32, f32::max);
        // Clear instrumentals and obvious vocals rarely benefit from a second pass.
        let needs_vocals = (0.03..0.45).contains(&peak);
        let vocals_secs =
            VocalModelKind::Vocals.length() as f64 / VocalModelKind::Vocals.rate() as f64;
        let offset = (seconds - vocals_secs).max(0.0);
        Ok(Self {
            events: smoothed,
            offset,
            seconds,
            needs_vocals,
        })
    }

    pub(super) fn needs_vocals(&self) -> bool {
        self.needs_vocals
    }

    pub(super) fn cues(&self, vocals: Option<&[f32]>) -> Result<MusicCues, VocalError> {
        let threshold = if self.needs_vocals { 0.15 } else { 0.20 };
        let mut singing: Vec<bool> = self.events.iter().map(|&e| e >= threshold).collect();
        let refined = vocals.is_some_and(|v| v.len() == VOCALS_OUTPUT);
        if self.needs_vocals
            && refined
            && let Some(vocals) = vocals
        {
            let rate = VocalModelKind::Vocals.rate() as f64 / VocalModelKind::Vocals.hop() as f64;
            // Clips under 30 s are zero-padded in the tensor, so clamp smoothing to real frames.
            let last =
                (((self.seconds - self.offset) * rate).ceil() as usize).clamp(1, vocals.len()) - 1;
            const RADIUS: usize = 17;
            let mut scratch = [0.0f32; RADIUS * 2 + 1];
            // Extra lead-in on a trimmed tail falls outside the separator's 30 s window.
            for (i, slot) in singing.iter_mut().enumerate() {
                if (i as f64 + 0.5) / MusicCues::TICKS >= self.offset {
                    let confirmed =
                        Self::median(vocals, last, i, rate, RADIUS, self.offset, &mut scratch);
                    *slot = self.events[i] * confirmed >= 0.03;
                }
            }
        } else if self.needs_vocals && !singing.iter().any(|&s| s) {
            // Leave weak, unchecked vocals unknown so a later play can retry refinement.
            return Err(VocalError::Unavailable);
        }
        MusicCues::from_singing(&singing, self.needs_vocals && !refined)
            .ok_or(VocalError::InvalidAudio)
    }

    fn smooth(scores: &[f32], count: usize, rate: f64, radius: usize) -> Vec<f32> {
        if scores.is_empty() || count == 0 {
            return Vec::new();
        }
        let last = scores.len() - 1;
        let mut scratch = vec![0.0f32; radius * 2 + 1];
        (0..count)
            .map(|tick| Self::median(scores, last, tick, rate, radius, 0.0, &mut scratch))
            .collect()
    }

    fn median(
        scores: &[f32],
        last: usize,
        tick: usize,
        rate: f64,
        radius: usize,
        offset: f64,
        scratch: &mut [f32],
    ) -> f32 {
        let time = (tick as f64 + 0.5) / MusicCues::TICKS - offset;
        let start = (time * rate).round_ties_even() as isize - radius as isize;
        let width = scratch.len();
        if start >= 0 && (start as usize) + width - 1 <= last {
            let lo = start as usize;
            scratch.copy_from_slice(&scores[lo..lo + width]);
        } else {
            for (i, slot) in scratch.iter_mut().enumerate() {
                let idx = (start + i as isize).clamp(0, last as isize) as usize;
                *slot = scores[idx];
            }
        }
        scratch.select_nth_unstable_by(radius, f32::total_cmp);
        scratch[radius]
    }
}

/// Drives local EfficientSED + optional Open-Unmix HQ vocal detection off the playback thread.
pub(super) struct SingingReader {
    tracker: Arc<dyn VocalTracking>,
    events_spectrum: Mutex<Option<VocalSpectrum>>,
    vocals_spectrum: Mutex<Option<VocalSpectrum>>,
    // Set while an unload waits on a spectrum in use, which the pass then frees.
    unload_pending: AtomicBool,
}

impl SingingReader {
    pub(super) fn new(tracker: Arc<dyn VocalTracking>) -> Self {
        Self {
            tracker,
            events_spectrum: Mutex::new(None),
            vocals_spectrum: Mutex::new(None),
            unload_pending: AtomicBool::new(false),
        }
    }

    pub(super) fn wants_stereo(&self) -> bool {
        self.tracker.has_refinement() && !crate::platform::battery_saver()
    }

    pub(super) fn detail(&self) -> CueDetail {
        if self.wants_stereo() {
            CueDetail::Singing
        } else {
            CueDetail::Provisional
        }
    }

    pub(super) fn read(
        &self,
        audio: &VocalAudio,
        cancel: &AtomicBool,
    ) -> Result<MusicCues, VocalError> {
        if cancel.load(Ordering::Relaxed) {
            return Err(VocalError::Cancelled);
        }
        if !MUSIC_RATES.contains(&audio.rate)
            || audio.mono.is_empty()
            || audio
                .side
                .as_ref()
                .is_some_and(|side| side.len() != audio.mono.len())
        {
            return Err(VocalError::InvalidAudio);
        }
        let seconds = audio.mono.len() as f64 / audio.rate;
        if !(1.0..=MusicCues::MAX_SECONDS).contains(&seconds) {
            return Err(VocalError::InvalidAudio);
        }
        let mix = audio.detection_mix();
        if !VocalAudio::is_valid(&mix) {
            return Err(VocalError::InvalidAudio);
        }

        let events_scores = self.events_scores(&mix, audio.rate, cancel)?;
        let activity = VocalActivity::new(&events_scores, seconds)?;

        let mut refinement = None;
        if activity.needs_vocals()
            && self.wants_stereo()
            && audio.side.as_deref().is_none_or(VocalAudio::is_valid)
        {
            match self.vocals_scores(audio, cancel) {
                Ok(scores) => refinement = Some(scores),
                Err(VocalError::Cancelled) => return Err(VocalError::Cancelled),
                // Keep the first pass if the optional refinement model cannot run.
                Err(VocalError::Unavailable | VocalError::InvalidAudio) => {}
            }
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(VocalError::Cancelled);
        }
        activity.cues(refinement.as_deref())
    }

    fn events_scores(
        &self,
        mono: &[f32],
        rate: f64,
        cancel: &AtomicBool,
    ) -> Result<Vec<f32>, VocalError> {
        let mut scratch = Vec::new();
        let samples = resample_channel(
            mono,
            None,
            rate,
            VocalModelKind::Events.rate() as f64,
            None,
            None,
            &mut scratch,
            cancel,
        )?;
        let hop = VocalModelKind::Events.length() / EVENTS_OUTPUT;
        let frames = samples.len().div_ceil(hop);
        let mut result = Vec::with_capacity(frames);
        let mut input = vec![0.0f32; VocalModelKind::Events.input_len()];
        self.with_spectrum(&self.events_spectrum, VocalModelKind::Events, |spectrum| {
            let mut first = 0;
            while first < frames {
                // Give a short final block real music on its left instead of mostly padding.
                let start = first.min(frames.saturating_sub(EVENTS_OUTPUT));
                spectrum.fill(samples, start * hop, 0, &mut input, false, cancel)?;
                let preds = self.run_events(&input, cancel)?;
                let lo = first - start;
                let hi = (frames - start).min(EVENTS_OUTPUT);
                result.extend_from_slice(&preds[lo..hi]);
                first += EVENTS_OUTPUT;
            }
            Ok(())
        })?;
        Ok(result)
    }

    fn vocals_scores(
        &self,
        audio: &VocalAudio,
        cancel: &AtomicBool,
    ) -> Result<Vec<f32>, VocalError> {
        let mono_only = audio.side.is_none();
        let channels = if mono_only { 1 } else { 2 };
        let mut input = vec![0.0f32; VocalModelKind::Vocals.input_len()];
        let tail_limit = VocalModelKind::Vocals.length();
        self.with_spectrum(&self.vocals_spectrum, VocalModelKind::Vocals, |spectrum| {
            let mut scratch = Vec::new();
            for channel in 0..channels {
                let samples = resample_channel(
                    &audio.mono,
                    audio.side.as_deref(),
                    audio.rate,
                    VocalModelKind::Vocals.rate() as f64,
                    Some(channel),
                    Some(tail_limit),
                    &mut scratch,
                    cancel,
                )?;
                let start = samples.len().saturating_sub(tail_limit);
                spectrum.fill(samples, start, channel, &mut input, mono_only, cancel)?;
            }
            // Drop the 5.3 MB channel scratch buffer before model inference runs.
            Ok(())
        })?;
        self.run_vocals(&input, cancel)
    }

    /// Runs `fill` on the spectrum in `slot`, then frees it should an `unload` have missed it.
    fn with_spectrum(
        &self,
        slot: &Mutex<Option<VocalSpectrum>>,
        kind: VocalModelKind,
        fill: impl FnOnce(&mut VocalSpectrum) -> Result<(), VocalError>,
    ) -> Result<(), VocalError> {
        let result = fill(
            slot.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get_or_insert_with(|| VocalSpectrum::new(kind)),
        );
        // Catch an `unload` that missed `try_lock` just before the lock was released.
        fence(Ordering::SeqCst);
        if self.unload_pending.load(Ordering::Acquire) {
            self.free_spectra();
        }
        result
    }

    fn run_events(&self, input: &[f32], cancel: &AtomicBool) -> Result<Vec<f32>, VocalError> {
        if cancel.load(Ordering::Relaxed) {
            return Err(VocalError::Cancelled);
        }
        let mut scores = self
            .tracker
            .predict_events(input, cancel)
            .map_err(|_| map_predict_err(cancel))?;
        validate_scores(&mut scores, EVENTS_OUTPUT)?;
        Ok(scores)
    }

    fn run_vocals(&self, input: &[f32], cancel: &AtomicBool) -> Result<Vec<f32>, VocalError> {
        if cancel.load(Ordering::Relaxed) {
            return Err(VocalError::Cancelled);
        }
        let mut scores = self
            .tracker
            .predict_vocals(input, cancel)
            .map_err(|_| map_predict_err(cancel))?;
        validate_scores(&mut scores, VOCALS_OUTPUT)?;
        Ok(scores)
    }

    pub(super) fn unload(&self) {
        self.tracker.unload();
        self.free_spectra();
    }

    pub(super) fn unload_if_idle(
        &self,
        now: Instant,
        events_idle: Duration,
        vocals_idle: Duration,
    ) -> Option<Duration> {
        let next = self.tracker.unload_if_idle(now, events_idle, vocals_idle);
        if next.is_none() {
            self.free_spectra();
        }
        next
    }

    /// Frees both spectra without blocking; a pass still filling one frees it once done.
    fn free_spectra(&self) {
        self.unload_pending.store(true, Ordering::SeqCst);
        let free = |slot: &Mutex<Option<VocalSpectrum>>| {
            let mut guard = match slot.try_lock() {
                Ok(guard) => guard,
                Err(TryLockError::Poisoned(e)) => e.into_inner(),
                Err(TryLockError::WouldBlock) => return false,
            };
            *guard = None;
            true
        };
        // `&` frees an idle slot even while the other is busy.
        if free(&self.events_spectrum) & free(&self.vocals_spectrum) {
            self.unload_pending.store(false, Ordering::Release);
        }
    }
}

fn map_predict_err(cancel: &AtomicBool) -> VocalError {
    if cancel.load(Ordering::Relaxed) {
        VocalError::Cancelled
    } else {
        VocalError::Unavailable
    }
}

fn validate_scores(scores: &mut [f32], expected: usize) -> Result<(), VocalError> {
    if scores.len() != expected {
        return Err(VocalError::Unavailable);
    }
    for s in scores.iter_mut() {
        if !s.is_finite() || *s < 0.0 || *s > 1.001 {
            return Err(VocalError::Unavailable);
        }
        *s = s.min(1.0);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn resample_channel<'a>(
    mono: &'a [f32],
    side: Option<&[f32]>,
    rate: f64,
    target: f64,
    channel: Option<usize>,
    tail_limit: Option<usize>,
    buffer: &'a mut Vec<f32>,
    cancel: &AtomicBool,
) -> Result<&'a [f32], VocalError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(VocalError::Cancelled);
    }
    let side = channel.and(side);
    if (rate - target).abs() < 1e-9 && side.is_none() {
        return Ok(mono);
    }
    if (rate - target).abs() < 1e-9
        && let (Some(side), Some(ch)) = (side, channel)
    {
        let start = tail_limit.map_or(0, |limit| mono.len().saturating_sub(limit));
        let count = mono.len() - start;
        buffer.resize(count, 0.0);
        combine_channel(&mono[start..], &side[start..], ch, buffer);
        return Ok(buffer.as_slice());
    }

    // Keep 256 samples of resampler warm-up before the tail window so transients settle cleanly.
    let source_start = tail_limit.map_or(0, |limit| {
        let needed = (limit as f64 * rate / target).ceil() as usize + 256;
        mono.len().saturating_sub(needed)
    });
    let source_count = mono.len() - source_start;
    let expected = (source_count as f64 * target / rate).round() as usize;
    let mut resampler = Resampler::new(rate, target).ok_or(VocalError::Unavailable)?;
    buffer.clear();
    buffer.reserve(expected);
    let append = |out: &mut Vec<f32>, run: &[f32]| {
        let taken = run.len().min(expected.saturating_sub(out.len()));
        if taken > 0 {
            out.extend_from_slice(&run[..taken]);
        }
    };

    const CHUNK: usize = 8_192;
    if let (Some(side), Some(ch)) = (side, channel) {
        let mut temp = vec![0.0f32; CHUNK.min(source_count)];
        let mut offset = 0;
        while offset < source_count {
            if cancel.load(Ordering::Relaxed) {
                return Err(VocalError::Cancelled);
            }
            let count = CHUNK.min(source_count - offset);
            let s = source_start + offset;
            combine_channel(
                &mono[s..s + count],
                &side[s..s + count],
                ch,
                &mut temp[..count],
            );
            resampler.add(&temp[..count], |run| append(buffer, run));
            offset += count;
        }
    } else {
        let mut offset = 0;
        while offset < source_count {
            if cancel.load(Ordering::Relaxed) {
                return Err(VocalError::Cancelled);
            }
            let count = CHUNK.min(source_count - offset);
            let s = source_start + offset;
            resampler.add(&mono[s..s + count], |run| append(buffer, run));
            offset += count;
        }
    }
    resampler.finish(|run| append(buffer, run));
    if buffer.is_empty() || buffer.len() + 1 < expected {
        return Err(VocalError::Unavailable);
    }
    Ok(buffer.as_slice())
}

fn combine_channel(mono: &[f32], side: &[f32], channel: usize, out: &mut [f32]) {
    if channel == 0 {
        for ((dst, &m), &s) in out.iter_mut().zip(mono).zip(side) {
            *dst = m + s;
        }
    } else {
        for ((dst, &m), &s) in out.iter_mut().zip(mono).zip(side) {
            *dst = m - s;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_power_matches_direct_fourier_sums_at_both_edges() {
        let mut spectrum = VocalSpectrum::new(VocalModelKind::Events);
        let mut input = vec![0.0f32; VocalModelKind::Events.input_len()];
        let cancel = AtomicBool::new(false);
        let mut samples = vec![0.0f32; 160_002];
        samples[0] = 4.0;
        samples[1] = 1.0;
        samples[2] = 0.5;
        samples[101] = -0.25;
        samples[80_051] = 1.0;
        samples[159_996] = 0.75;
        samples[160_000] = -1.0;
        samples[160_001] = 4.0;
        spectrum
            .fill(&samples, 1, 0, &mut input, false, &cancel)
            .unwrap();
        let reference: [(usize, [f32; 7]); 4] = [
            (
                0,
                [
                    -2.323619, 0.961655, 1.012625, 0.972691, 1.076393, 0.847619, 0.945539,
                ],
            ),
            (
                1,
                [
                    -2.323619, 0.033214, 0.080679, 0.048024, 0.363647, 0.558204, 0.814324,
                ],
            ),
            (
                500,
                [
                    -2.323619, -0.553637, -0.259249, 0.167430, 0.698139, 1.145645, 1.395617,
                ],
            ),
            (
                999,
                [
                    -2.323619, -0.124815, -0.065416, -0.010206, 0.257149, 0.082848, 0.329543,
                ],
            ),
        ];
        for (frame, values) in reference {
            for (band, expected) in [0, 1, 10, 31, 64, 99, 127].into_iter().zip(values) {
                let actual = input[band * EVENTS_FRAMES + frame];
                assert!(
                    (actual - expected).abs() < 1e-4,
                    "frame {frame}, band {band}: got {actual}, want {expected}"
                );
            }
        }

        // Single sample leaves one nonzero difference against padded silence.
        spectrum
            .fill(&[1.0], 0, 0, &mut input, false, &cancel)
            .unwrap();
        assert!((input[127_000] - 1.186_01).abs() < 1e-4);
        assert!((input[127_999] + 2.323619).abs() < 1e-4);
    }

    #[test]
    fn vocal_magnitudes_keep_channels_separate_and_reflect_before_windowing() {
        let mut spectrum = VocalSpectrum::new(VocalModelKind::Vocals);
        let mut input = vec![0.0f32; VocalModelKind::Vocals.input_len()];
        let cancel = AtomicBool::new(false);
        let ones = vec![1.0f32; 1_323_000];
        spectrum
            .fill(&ones, 0, 0, &mut input, false, &cancel)
            .unwrap();
        spectrum
            .fill(&[4.0, 0.0, 1.0], 1, 1, &mut input, false, &cancel)
            .unwrap();
        for frame in [0, 600, 1_291] {
            let start = frame * (2 * VOCALS_BINS);
            assert!((input[start] - 2_048.0).abs() < 1e-3);
            assert!((input[start + 1] - 1_024.0).abs() < 1e-3);
            assert!(input[start + 1_486] < 1e-3);
        }
        // Reflected impulse pair produces a cosine across the first frame.
        assert!((input[1_487] - 1.999999).abs() < 1e-5);
        assert!((input[2_973] - 1.301693).abs() < 1e-5);
        assert_eq!(*input.last().unwrap(), 0.0);

        spectrum
            .fill(&[1.0, 0.25], 0, 0, &mut input, true, &cancel)
            .unwrap();
        for bin in [0, 1, 1_486] {
            assert_eq!(input[bin], input[VOCALS_BINS + bin]);
            assert_eq!(input[600 * (2 * VOCALS_BINS) + bin], 0.0);
            assert_eq!(input[600 * (2 * VOCALS_BINS) + VOCALS_BINS + bin], 0.0);
        }
    }

    #[test]
    fn vocal_spectrum_rejects_invalid_offsets_and_layouts() {
        let mut spectrum = VocalSpectrum::new(VocalModelKind::Events);
        let mut input = vec![0.0f32; VocalModelKind::Events.input_len()];
        let mut wrong = vec![0.0f32; 128];
        let cancel = AtomicBool::new(false);
        assert_eq!(
            spectrum.fill(&[], 1, 0, &mut input, false, &cancel),
            Err(VocalError::InvalidAudio)
        );
        assert_eq!(
            spectrum.fill(&[], 0, 1, &mut input, false, &cancel),
            Err(VocalError::InvalidAudio)
        );
        assert_eq!(
            spectrum.fill(&[], 0, 0, &mut wrong, false, &cancel),
            Err(VocalError::InvalidAudio)
        );
        assert_eq!(
            spectrum.fill(&[], 0, 0, &mut input, true, &cancel),
            Err(VocalError::InvalidAudio)
        );
    }

    #[test]
    fn vocal_activity_two_pass_fusion_thresholds_and_provisional_fallback() {
        // Clear instrumental: peak < 0.03 does not request vocals and produces unsung Singing cues.
        let low = VocalActivity::new(&vec![0.01; 250], 10.0).unwrap();
        assert!(!low.needs_vocals());
        let cues = low.cues(None).unwrap();
        assert_eq!(cues.detail, CueDetail::Singing);
        assert!(cues.vocals(10.0, 100, None, 0.0).is_empty());

        // Clear vocal: peak >= 0.45 skips refinement and uses 0.20 threshold.
        let mut clear = vec![0.0; 250];
        clear[50..150].fill(0.5);
        let high = VocalActivity::new(&clear, 10.0).unwrap();
        assert!(!high.needs_vocals());
        let cues = high.cues(None).unwrap();
        assert_eq!(cues.detail, CueDetail::Singing);
        assert!(!cues.vocals(10.0, 100, None, 0.0).is_empty());

        // Uncertain weak peak [0.03, 0.15): needs vocals; without refinement returns Unavailable.
        let mut weak = vec![0.0; 250];
        weak[50..150].fill(0.10);
        let uncertain = VocalActivity::new(&weak, 10.0).unwrap();
        assert!(uncertain.needs_vocals());
        assert_eq!(uncertain.cues(None), Err(VocalError::Unavailable));
        // With refinement confirming energy ratio 0.4 -> 0.10 * 0.4 = 0.04 >= 0.03 -> sung!
        let confirmed = uncertain.cues(Some(&vec![0.4; VOCALS_OUTPUT])).unwrap();
        assert_eq!(confirmed.detail, CueDetail::Singing);
        assert!(!confirmed.vocals(10.0, 100, None, 0.0).is_empty());

        // Uncertain mid peak [0.15, 0.45): without refinement falls back to Provisional singing cues.
        let mut mid = vec![0.0; 250];
        mid[50..150].fill(0.25);
        let provisional = VocalActivity::new(&mid, 10.0).unwrap().cues(None).unwrap();
        assert_eq!(provisional.detail, CueDetail::Provisional);
        assert!(!provisional.vocals(10.0, 100, None, 0.0).is_empty());
    }

    #[test]
    fn singing_reader_handles_invalid_audio_cancel_refinement_and_busy_unload() {
        struct StubTracker {
            event_score: f32,
            vocal_score: Option<f32>,
        }
        impl VocalTracking for StubTracker {
            fn has_refinement(&self) -> bool {
                self.vocal_score.is_some()
            }
            fn predict_events(
                &self,
                spectrum: &[f32],
                _cancel: &AtomicBool,
            ) -> Result<Vec<f32>, String> {
                assert_eq!(spectrum.len(), VocalModelKind::Events.input_len());
                Ok(vec![self.event_score; EVENTS_OUTPUT])
            }
            fn predict_vocals(
                &self,
                spectrum: &[f32],
                _cancel: &AtomicBool,
            ) -> Result<Vec<f32>, String> {
                assert_eq!(spectrum.len(), VocalModelKind::Vocals.input_len());
                self.vocal_score
                    .map(|v| vec![v; VOCALS_OUTPUT])
                    .ok_or_else(|| "unavailable".to_owned())
            }
        }

        let reader = SingingReader::new(Arc::new(StubTracker {
            event_score: 0.10,
            vocal_score: None,
        }));
        let cancel = AtomicBool::new(false);
        let mono = vec![0.1f32; 22_050];
        // Invalid rate, mismatched side, too short, NaN.
        for bad in [
            VocalAudio {
                mono: mono.clone(),
                side: None,
                rate: 16_000.0,
            },
            VocalAudio {
                mono: mono.clone(),
                side: Some(vec![0.0; 10]),
                rate: 22_050.0,
            },
            VocalAudio {
                mono: vec![0.1; 100],
                side: None,
                rate: 22_050.0,
            },
            VocalAudio {
                mono: vec![f32::NAN; 22_050],
                side: None,
                rate: 22_050.0,
            },
        ] {
            assert_eq!(reader.read(&bad, &cancel), Err(VocalError::InvalidAudio));
        }

        let valid = VocalAudio {
            mono: mono.clone(),
            side: Some(vec![0.0; 22_050]),
            rate: 22_050.0,
        };
        // Weak score without refinement returns Unavailable.
        assert_eq!(reader.read(&valid, &cancel), Err(VocalError::Unavailable));
        // Cancelled returns Cancelled immediately.
        cancel.store(true, Ordering::Relaxed);
        assert_eq!(reader.read(&valid, &cancel), Err(VocalError::Cancelled));

        // An unload never waits on a spectrum in use; the pass frees it once done.
        let busy = reader.with_spectrum(&reader.events_spectrum, VocalModelKind::Events, |_| {
            reader.unload();
            assert!(reader.unload_pending.load(Ordering::Acquire));
            Ok(())
        });
        assert_eq!(busy, Ok(()));
        assert!(reader.events_spectrum.lock().unwrap().is_none());
        assert!(!reader.unload_pending.load(Ordering::Acquire));

        // With refinement (when not on Battery Saver) returns Singing cues.
        cancel.store(false, Ordering::Relaxed);
        let refined_reader = SingingReader::new(Arc::new(StubTracker {
            event_score: 0.10,
            vocal_score: Some(0.5),
        }));
        if refined_reader.wants_stereo() {
            let cues = refined_reader.read(&valid, &cancel).unwrap();
            assert_eq!(cues.detail, CueDetail::Singing);
            assert!(!cues.vocals(22_050.0, 22_050, None, 0.0).is_empty());
        }
    }
}
