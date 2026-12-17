//! Gapless, crossfaded, and dual-deck Automix transitions: opening ahead, holding the
//! outgoing tail, running optional beat-model predictions, streaming `Stretch`, and fading skips.

use std::{
    collections::VecDeque,
    sync::{
        Arc, PoisonError, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
};

use super::{
    BUFFER_AHEAD_SECS, Engine, SILENCE, Skip, Track,
    automix::{
        self, Analysis, AutomixAnalyses, BeatTracking, Meter, Mixer, Seed, Style, TailAnalysis,
        Voice, Voices, Window, equal_power,
    },
    beat_mel::BeatMel,
    downmix_mono,
    music_cues::{MusicCues, MusicSamples, VocalAudio},
    resample::PlaybackResampler,
    stretch::{self, Stretch},
    tone::{Tone, ToneMeter},
    vocal_spectrum::{SingingReader, VocalError, VocalTracking},
};
use crate::audio::{
    AutomixKey, AutomixStore, Command, FadeCurve, Opening, PlayerEvent, SILENCE_TRIM_SECS, Sung,
    TrackFormat, Transition,
    decode::{Decoded, Decoder},
    loudness_gain,
    output::{Output, Warp},
    source::Download,
};

/// Audio the device is always given, out of a hold if need be, so a slow download
/// shortens the blend rather than starving playback.
pub(super) const LOW_WATER_SECS: f64 = 1.0;
/// Skip fade duration: long enough not to click, short enough to feel snappy.
const SKIP_FADE_SECS: f64 = 0.4;
/// A seek's fade, and the shortest any skip fade ramps the new audio in over.
pub(super) const SEEK_FADE_SECS: f64 = 0.01;
/// Frames downmixed to mono at a time so meter, tone, and beat mel share one L1-hot pass.
const MONO_CHUNK_FRAMES: usize = 8_192;
const HELD_BLOCK_SAMPLES: usize = 4_096;

struct PcmBlock {
    samples: Vec<f32>,
    head: usize,
}

impl PcmBlock {
    #[inline]
    fn active(&self) -> &[f32] {
        &self.samples[self.head..]
    }

    #[inline]
    fn len(&self) -> usize {
        self.samples.len() - self.head
    }

    #[inline]
    fn room(&self) -> usize {
        HELD_BLOCK_SAMPLES.saturating_sub(self.samples.len())
    }
}

// Block ring of f32 PCM: drained blocks free as they go, and nothing gets requantised.
#[derive(Default)]
pub(super) struct HeldPcm {
    blocks: VecDeque<PcmBlock>,
    len: usize,
}

impl HeldPcm {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn len(&self) -> usize {
        self.len
    }

    pub(super) fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(super) fn clear(&mut self) {
        self.blocks.clear();
        self.blocks.shrink_to_fit();
        self.len = 0;
    }

    pub(super) fn truncate(&mut self, len: usize) {
        if len >= self.len {
            return;
        }
        if len == 0 {
            self.clear();
            return;
        }
        let mut drop_n = self.len - len;
        while drop_n > 0 {
            let back = self.blocks.back_mut().expect("len matches blocks");
            let avail = back.len();
            if drop_n >= avail {
                drop_n -= avail;
                self.blocks.pop_back();
            } else {
                let new_end = back.samples.len() - drop_n;
                back.samples.truncate(new_end);
                drop_n = 0;
            }
        }
        self.len = len;
    }

    pub(super) fn extend_from_f32(&mut self, mut samples: &[f32]) {
        self.len += samples.len();
        while !samples.is_empty() {
            if self.blocks.back().is_none_or(|b| b.room() == 0) {
                self.blocks.push_back(PcmBlock {
                    samples: Vec::with_capacity(HELD_BLOCK_SAMPLES),
                    head: 0,
                });
            }
            let back = self.blocks.back_mut().expect("just pushed");
            let (chunk, rest) = samples.split_at(samples.len().min(back.room()));
            back.samples.extend_from_slice(chunk);
            samples = rest;
        }
    }

    pub(super) fn extend_held(&mut self, other: Self) {
        if other.is_empty() {
            return;
        }
        self.len += other.len;
        self.blocks.extend(other.blocks);
    }

    pub(super) fn split_off(&mut self, at: usize) -> Self {
        assert!(at <= self.len, "split_off out of bounds");
        if at == 0 {
            return std::mem::take(self);
        }
        if at == self.len {
            return Self::new();
        }
        let mut rest_blocks = VecDeque::new();
        let mut rem = at;
        let mut idx = 0;
        while idx < self.blocks.len() {
            let b_len = self.blocks[idx].len();
            if rem < b_len {
                break;
            }
            rem -= b_len;
            idx += 1;
        }
        let tail = self.blocks.split_off(idx + usize::from(rem > 0));
        if rem > 0 {
            let split_block = &mut self.blocks[idx];
            let cut = split_block.head + rem;
            let right_samples = split_block.samples.split_off(cut);
            rest_blocks.push_back(PcmBlock {
                samples: right_samples,
                head: 0,
            });
        }
        rest_blocks.extend(tail);
        let rest_len = self.len - at;
        self.len = at;
        self.blocks.shrink_to_fit();
        Self {
            blocks: rest_blocks,
            len: rest_len,
        }
    }

    pub(super) fn drain_into_deque(&mut self, n: usize, dst: &mut VecDeque<f32>) {
        let mut take = n.min(self.len);
        if take == 0 {
            return;
        }
        dst.reserve(take);
        self.len -= take;
        while take > 0 {
            let front = self.blocks.front_mut().expect("len matches blocks");
            let avail = front.len();
            let count = take.min(avail);
            dst.extend(&front.samples[front.head..front.head + count]);
            front.head += count;
            take -= count;
            if front.head == front.samples.len() {
                self.blocks.pop_front();
            }
        }
    }

    fn drain_discard(&mut self, n: usize) {
        let mut take = n.min(self.len);
        if take == 0 {
            return;
        }
        self.len -= take;
        while take > 0 {
            let front = self.blocks.front_mut().expect("len matches blocks");
            let avail = front.len();
            if take >= avail {
                take -= avail;
                self.blocks.pop_front();
            } else {
                front.head += take;
                take = 0;
            }
        }
        if self.len == 0 {
            self.clear();
        }
    }

    fn pull_f32(&self, pos: usize, dst: &mut Vec<f32>, max_samples: usize) -> usize {
        let take = self.len.saturating_sub(pos).min(max_samples);
        if take == 0 {
            return 0;
        }
        dst.reserve(take);
        let mut skip = pos;
        let mut rem = take;
        for block in &self.blocks {
            let active = block.active();
            if skip >= active.len() {
                skip -= active.len();
                continue;
            }
            let slice = &active[skip..];
            let count = rem.min(slice.len());
            dst.extend_from_slice(&slice[..count]);
            skip = 0;
            rem -= count;
            if rem == 0 {
                break;
            }
        }
        take
    }

    fn trailing_silent(&self, channels: usize, limit: usize) -> usize {
        if channels == 0 || limit < channels {
            return 0;
        }
        let max_frames = limit.min(self.len) / channels;
        let mut rev = self
            .blocks
            .iter()
            .rev()
            .flat_map(|b| b.active().iter().rev());
        let mut silent_frames = 0;
        while silent_frames < max_frames {
            if (0..channels).any(|_| rev.next().is_none_or(|s| s.abs() >= SILENCE)) {
                break;
            }
            silent_frames += 1;
        }
        silent_frames * channels
    }
}

/// Streaming incoming `Stretch` deck owned by `Track` until handed back and drained.
pub(super) struct IncomingDeck {
    reader: stretch::Reader,
    hand_back_pending: bool,
}

impl IncomingDeck {
    fn new(curve: Stretch, rate: u32) -> Option<Self> {
        Some(Self {
            reader: stretch::Reader::new(curve, f64::from(rate))?,
            hand_back_pending: false,
        })
    }

    pub(super) fn leave(&mut self) {
        if self.reader.is_unity() && self.reader.dry() {
            self.reader.hand_back();
        } else {
            self.hand_back_pending = true;
        }
    }

    pub(super) fn try_hand_back(&mut self) {
        if self.hand_back_pending && self.reader.is_unity() && self.reader.dry() {
            self.reader.hand_back();
            self.hand_back_pending = false;
        }
    }

    pub(super) fn render(&mut self) -> usize {
        self.reader.render()
    }

    pub(super) fn available(&self) -> usize {
        self.reader.available()
    }

    pub(super) fn take(&mut self, dst: &mut Vec<f32>, count: usize, channels: usize) -> usize {
        self.reader.take_interleaved(dst, count, channels)
    }

    pub(super) fn append(&mut self, samples: &[f32], channels: usize) {
        self.reader.append_interleaved(samples, channels);
    }

    pub(super) fn end_input(&mut self) {
        self.reader.end_input();
    }

    pub(super) fn finished(&self) -> bool {
        self.reader.drained() || self.reader.input_ended()
    }
}

enum BeatReply {
    Seed(Option<Seed>),
    Analysis {
        analysis: Analysis,
        seeded: bool,
        modelled: bool,
    },
}

/// In-flight beat-model prediction for one window, cancelling automatically when dropped.
pub(super) struct BeatAsk {
    meter: Option<Meter>,
    frames: usize,
    tone: Option<Tone>,
    start: f64,
    unseeded: Option<Analysis>,
    rx: Receiver<Result<BeatReply, String>>,
    cancel: Arc<AtomicBool>,
    sound_end: Option<u64>,
    saveable: bool,
}

impl Drop for BeatAsk {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl BeatAsk {
    fn unseeded(&mut self) -> &Analysis {
        if self.unseeded.is_none() {
            let meter = self.meter.as_ref().expect("beat ask has meter or fallback");
            self.unseeded = Some(meter.analysis(self.frames, None, None, self.tone.clone()));
        }
        self.unseeded.as_ref().unwrap()
    }

    /// Takes the fallback analysis out rather than cloning it.
    fn into_unseeded(mut self) -> Analysis {
        self.unseeded();
        self.unseeded.take().unwrap()
    }

    /// Returns `(analysis, seeded, modelled)` once the background worker finishes.
    fn try_finish(&mut self, rate: u32) -> Option<(Analysis, bool, bool)> {
        match self.rx.try_recv() {
            Ok(Ok(BeatReply::Seed(seed))) => {
                let beats = seed.and_then(|s| s.beats(f64::from(rate), self.start, self.frames));
                let seeded = beats.is_some();
                let analysis = match beats {
                    Some(beats) => self
                        .meter
                        .as_ref()
                        .expect("seeded reply requires meter")
                        .analysis(self.frames, Some(beats), None, self.tone.clone()),
                    None => self.unseeded().clone(),
                };
                Some((analysis, seeded, true))
            }
            Ok(Ok(BeatReply::Analysis {
                analysis,
                seeded,
                modelled,
            })) => Some((analysis, seeded, modelled)),
            Ok(Err(e)) => {
                log::debug!("beat model failed: {e}");
                Some((self.unseeded().clone(), false, false))
            }
            Err(mpsc::TryRecvError::Disconnected) => Some((self.unseeded().clone(), false, false)),
            Err(mpsc::TryRecvError::Empty) => None,
        }
    }
}

/// In-flight vocal cue scan for one window, cancelling automatically when dropped.
pub(super) struct VocalAsk {
    frames: usize,
    rx: Receiver<Result<MusicCues, VocalError>>,
    cancel: Arc<AtomicBool>,
    sound_end: Option<u64>,
    saveable: bool,
}

impl Drop for VocalAsk {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl VocalAsk {
    /// Returns `Some(Some((voice, cues)))` on success, `Some(None)` on error, or `None` if pending.
    fn try_finish(&mut self, rate: u32) -> Option<Option<(Voice, MusicCues)>> {
        match self.rx.try_recv() {
            Ok(Ok(cues)) => {
                let voice = cues.voice(f64::from(rate), self.frames);
                Some(Some((voice, cues)))
            }
            Ok(Err(e)) => {
                log::debug!("vocal model skipped window: {e:?}");
                Some(None)
            }
            Err(mpsc::TryRecvError::Disconnected) => Some(None),
            Err(mpsc::TryRecvError::Empty) => None,
        }
    }
}

fn spawn_vocal_ask(
    reader: Arc<SingingReader>,
    audio: VocalAudio,
    frames: usize,
    sound_end: Option<u64>,
    saveable: bool,
    name: &str,
    wake: Weak<Sender<Command>>,
) -> Option<VocalAsk> {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);
    if let Err(e) = thread::Builder::new().name(name.into()).spawn(move || {
        let result = reader.read(&audio, &worker_cancel);
        let _ = tx.send(result);
        wake_engine(&wake);
    }) {
        log::warn!("could not start {name}: {e}");
        return None;
    }
    Some(VocalAsk {
        frames,
        rx,
        cancel,
        sound_end,
        saveable,
    })
}

fn wake_engine(wake: &Weak<Sender<Command>>) {
    if let Some(tx) = wake.upgrade() {
        let _ = tx.send(Command::Wake);
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_beat_ask(
    tracker: Arc<dyn BeatTracking>,
    mel: Vec<f32>,
    meter: Meter,
    frames: usize,
    tone: Option<Tone>,
    start: f64,
    sound_end: Option<u64>,
    saveable: bool,
    name: &str,
    wake: Weak<Sender<Command>>,
) -> Result<BeatAsk, Box<Analysis>> {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);
    if let Err(e) = thread::Builder::new().name(name.into()).spawn(move || {
        let result = tracker.seed(&mel, &worker_cancel).map(BeatReply::Seed);
        let _ = tx.send(result);
        wake_engine(&wake);
    }) {
        log::warn!("could not start {name}: {e}");
        return Err(Box::new(meter.analysis(frames, None, None, tone)));
    }
    Ok(BeatAsk {
        meter: Some(meter),
        frames,
        tone,
        start,
        unseeded: None,
        rx,
        cancel,
        sound_end,
        saveable,
    })
}

fn save_window(
    store: Option<&Arc<dyn AutomixStore>>,
    key: Option<&AutomixKey>,
    window: Window,
    analysis: &Analysis,
    sound_end: Option<u64>,
    modelled: bool,
) {
    let (Some(store), Some(key)) = (store, key) else {
        return;
    };
    let mut partial = AutomixAnalyses::default();
    match window {
        Window::Intro => partial.intro = Some(analysis.clone()),
        Window::Tail => {
            partial.tail = Some(TailAnalysis {
                end: sound_end.unwrap_or(analysis.frames as u64),
                analysis: analysis.clone(),
            });
        }
    }
    partial.mark(window, modelled);
    store.put(&key.key, key.bytes, partial);
}

fn merge_analysis_into(slot: &mut Option<Analysis>, incoming: Analysis) {
    match slot {
        Some(existing) if existing.frames == incoming.frames => existing.absorb(incoming),
        _ => *slot = Some(incoming),
    }
}

fn poll_intro_ask(
    next: &mut Next,
    rate: u32,
    store: Option<&Arc<dyn AutomixStore>>,
) -> (bool, bool) {
    let mut beat_done = false;
    if let Some(ask) = &mut next.intro_ask
        && let Some((mut analysis, _, modelled)) = ask.try_finish(rate)
    {
        if let Some((voice, cues)) = next.intro_vocals.take() {
            analysis.update(None, Some(voice), Some(cues));
        }
        if ask.saveable {
            save_window(
                store,
                next.cache_key.as_ref(),
                Window::Intro,
                &analysis,
                None,
                modelled,
            );
        }
        merge_analysis_into(&mut next.intro_analysis, analysis);
        next.intro_modelled |= modelled;
        next.intro_ask = None;
        beat_done = true;
    }
    let vocal_done = take_vocals(
        &mut next.intro_vocal_ask,
        rate,
        next.intro_analysis.as_mut(),
        |vocals| next.intro_vocals = Some(vocals),
        |analysis, _| {
            save_window(
                store,
                next.cache_key.as_ref(),
                Window::Intro,
                analysis,
                None,
                next.intro_modelled,
            );
        },
    )
    .is_some();
    (beat_done, vocal_done)
}

/// Moves a finished vocal scan into `analysis`, saving it when the ask allows, or into `stash`
/// while there is no analysis yet. `None` while pending, else whether the scan found cues.
fn take_vocals(
    slot: &mut Option<VocalAsk>,
    rate: u32,
    analysis: Option<&mut Analysis>,
    stash: impl FnOnce((Voice, MusicCues)),
    save: impl FnOnce(&Analysis, Option<u64>),
) -> Option<bool> {
    let ask = slot.as_mut()?;
    let found = ask.try_finish(rate)?;
    let (saveable, sound_end) = (ask.saveable, ask.sound_end);
    *slot = None;
    let Some((voice, cues)) = found else {
        return Some(false);
    };
    match analysis {
        Some(analysis) => {
            analysis.update(None, Some(voice), Some(cues));
            if saveable {
                save(analysis, sound_end);
            }
        }
        None => stash((voice, cues)),
    }
    Some(true)
}

fn feed_mono_chunk(
    audible: &[f32],
    meter: &mut Meter,
    tone: &mut Option<ToneMeter>,
    mel: &mut Option<BeatMel>,
) {
    meter.add_mono(audible);
    if let Some(tm) = tone.as_mut() {
        tm.add_mono(audible);
    }
    if let Some(bm) = mel.as_mut() {
        bm.add_mono(audible);
    }
}

/// Splits interleaved stereo into its mid (`mono`) and left channels.
fn split_stereo(src: &[f32], mono: &mut [f32], left: &mut [f32]) {
    for ((m, l), frame) in mono.iter_mut().zip(left).zip(src.as_chunks::<2>().0) {
        *l = frame[0];
        *m = 0.5 * (frame[0] + frame[1]);
    }
}

/// Feeds interleaved audio to `meter`, `tone`, `mel`, and `music`, protecting phase-inverted stereo.
#[allow(clippy::too_many_arguments)]
fn feed_meters(
    samples: &[f32],
    channels: usize,
    mono: &mut Vec<f32>,
    left: &mut Vec<f32>,
    meter: &mut Meter,
    tone: &mut Option<ToneMeter>,
    mel: &mut Option<BeatMel>,
    music: &mut Option<MusicSamples>,
) {
    let ch = channels.max(1);
    let total_frames = samples.len() / ch;
    if total_frames == 0 {
        return;
    }
    if ch == 1 {
        feed_mono_chunk(samples, meter, tone, mel);
        if let Some(m) = music.as_mut() {
            m.add(samples, None);
        }
        return;
    }
    let chunk_frames = total_frames.min(MONO_CHUNK_FRAMES);
    if mono.len() < chunk_frames {
        mono.resize(chunk_frames, 0.0);
    }
    if ch == 2 && left.len() < chunk_frames {
        left.resize(chunk_frames, 0.0);
    }
    for chunk in samples[..total_frames * ch].chunks(MONO_CHUNK_FRAMES * ch) {
        let frames = chunk.len() / ch;
        let dst = &mut mono[..frames];
        if ch == 2 {
            let left_dst = &mut left[..frames];
            split_stereo(chunk, dst, left_dst);
            let audible = VocalAudio::audible_mix(dst, left_dst);
            feed_mono_chunk(audible, meter, tone, mel);
            if let Some(m) = music.as_mut() {
                m.add(dst, Some(audible));
                m.add_side(left_dst, dst);
            }
        } else {
            downmix_mono(chunk, ch, dst);
            feed_mono_chunk(dst, meter, tone, mel);
            if let Some(m) = music.as_mut() {
                m.add(dst, None);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn feed_mono_chunk_with_mel_skip(
    mono: &mut [f32],
    left: Option<&[f32]>,
    fed_frames: &mut usize,
    mel_skip: usize,
    meter: &mut Meter,
    tone: &mut Option<ToneMeter>,
    mel: &mut Option<BeatMel>,
    music: &mut Option<MusicSamples>,
) {
    let audible = match left {
        Some(l) => VocalAudio::audible_mix(mono, l),
        None => &*mono,
    };
    meter.add_mono(audible);
    if let Some(tm) = tone.as_mut() {
        tm.add_mono(audible);
    }
    if let Some(bm) = mel.as_mut() {
        let end = *fed_frames + audible.len();
        if end > mel_skip {
            let off = mel_skip.saturating_sub(*fed_frames);
            bm.add_mono(&audible[off..]);
        }
    }
    if let Some(m) = music.as_mut() {
        m.add(mono, Some(audible));
        if let Some(l) = left {
            m.add_side(l, mono);
        }
    }
    *fed_frames += mono.len();
}

// Streams held PCM blocks into Meter, ToneMeter, BeatMel, and MusicSamples in one L1-hot pass.
#[allow(clippy::too_many_arguments)]
fn feed_meters_held(
    held: &HeldPcm,
    channels: usize,
    mel_skip: usize,
    mono: &mut Vec<f32>,
    left: &mut Vec<f32>,
    meter: &mut Meter,
    tone: &mut Option<ToneMeter>,
    mel: &mut Option<BeatMel>,
    music: &mut Option<MusicSamples>,
) {
    let ch = channels.max(1);
    let total_frames = held.len() / ch;
    if total_frames == 0 {
        return;
    }
    let chunk_frames = total_frames.min(MONO_CHUNK_FRAMES);
    mono.clear();
    mono.reserve(chunk_frames);
    left.clear();
    if ch == 2 {
        left.reserve(chunk_frames);
    }
    let inv_ch = 1.0 / ch as f32;
    let mut carry_sum = 0.0f32;
    let mut carry_left = 0.0f32;
    let mut carry_ch = 0usize;
    let mut fed_frames = 0usize;

    for block in &held.blocks {
        let mut slice = block.active();
        if carry_ch > 0 {
            let need = ch - carry_ch;
            let take = need.min(slice.len());
            carry_sum += slice[..take].iter().sum::<f32>();
            carry_ch += take;
            slice = &slice[take..];
            if carry_ch == ch {
                mono.push(carry_sum * inv_ch);
                if ch == 2 {
                    left.push(carry_left);
                }
                carry_sum = 0.0;
                carry_left = 0.0;
                carry_ch = 0;
                if mono.len() == MONO_CHUNK_FRAMES {
                    let l = (ch == 2).then_some(left.as_slice());
                    feed_mono_chunk_with_mel_skip(
                        mono,
                        l,
                        &mut fed_frames,
                        mel_skip,
                        meter,
                        tone,
                        mel,
                        music,
                    );
                    mono.clear();
                    left.clear();
                }
            }
        }
        let whole_frames = slice.len() / ch;
        let mut off = 0;
        while off < whole_frames {
            let room = MONO_CHUNK_FRAMES - mono.len();
            let take = (whole_frames - off).min(room);
            let start = mono.len();
            mono.resize(start + take, 0.0);
            if ch == 2 {
                left.resize(start + take, 0.0);
                let src = &slice[off * 2..(off + take) * 2];
                split_stereo(src, &mut mono[start..], &mut left[start..]);
            } else {
                downmix_mono(&slice[off * ch..(off + take) * ch], ch, &mut mono[start..]);
            }
            off += take;
            if mono.len() == MONO_CHUNK_FRAMES {
                let l = (ch == 2).then_some(left.as_slice());
                feed_mono_chunk_with_mel_skip(
                    mono,
                    l,
                    &mut fed_frames,
                    mel_skip,
                    meter,
                    tone,
                    mel,
                    music,
                );
                mono.clear();
                left.clear();
            }
        }
        let rem = &slice[whole_frames * ch..];
        if !rem.is_empty() {
            if ch == 2 {
                carry_left = rem[0];
            }
            carry_sum += rem.iter().sum::<f32>();
            carry_ch = rem.len();
        }
    }
    if !mono.is_empty() {
        let l = (ch == 2).then_some(left.as_slice());
        feed_mono_chunk_with_mel_skip(mono, l, &mut fed_frames, mel_skip, meter, tone, mel, music);
        mono.clear();
        left.clear();
    }
}

struct CollectedIntro {
    meter: Meter,
    tone: Option<Tone>,
    mel: Option<BeatMel>,
    music: Option<VocalAudio>,
    frames: usize,
}

struct ScannedIntro {
    analysis: Option<Analysis>,
    beat_ask: Option<BeatAsk>,
    vocal_ask: Option<VocalAsk>,
    frames: usize,
}

#[allow(clippy::too_many_arguments)]
fn collect_intro(
    decoder: &mut Decoder,
    scratch: &mut Vec<f32>,
    mut eof: bool,
    rate: u32,
    channels: usize,
    speed: f64,
    want_mel: bool,
    want_music: Option<bool>,
    cancel: Option<&AtomicBool>,
) -> Result<CollectedIntro, String> {
    let ch = channels.max(1);
    let wanted = samples_in(automix::INTRO_SECS / speed, rate, ch);
    let wanted_frames = wanted / ch;
    let mut meter = Meter::new(rate, wanted_frames, speed);
    let mut tone = ToneMeter::new(f64::from(rate));
    let mut mel = want_mel
        .then(|| BeatMel::new(f64::from(rate), automix::INTRO_SECS))
        .flatten();
    let mut music = want_music
        .and_then(|stereo| MusicSamples::new(f64::from(rate), wanted_frames, stereo && ch == 2));
    let mut mono = Vec::new();
    let mut left = Vec::new();
    let mut total_samples = 0usize;
    if !scratch.is_empty() {
        total_samples += scratch.len();
        feed_meters(
            scratch, ch, &mut mono, &mut left, &mut meter, &mut tone, &mut mel, &mut music,
        );
        scratch.clear();
    }
    while !eof && total_samples < wanted {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err("cancelled".to_owned());
        }
        scratch.clear();
        let decoded = decoder.decode_next(scratch)?;
        if !scratch.is_empty() {
            total_samples += scratch.len();
            feed_meters(
                scratch, ch, &mut mono, &mut left, &mut meter, &mut tone, &mut mel, &mut music,
            );
        }
        if matches!(decoded, Decoded::EndOfStream) {
            eof = true;
        }
    }
    let frames = total_samples / ch;
    // Decoding stops on a packet boundary past the window, which MusicSamples never holds.
    let music = music.and_then(|m| m.finish(frames.min(wanted_frames)));
    Ok(CollectedIntro {
        meter,
        tone: tone.and_then(|tm| tm.tone()),
        mel,
        music,
        frames,
    })
}

// Streams up to 30 s through `scratch` into Meter, ToneMeter, BeatMel, and MusicSamples.
#[allow(clippy::too_many_arguments)]
fn scan_intro(
    decoder: &mut Decoder,
    scratch: &mut Vec<f32>,
    eof: bool,
    rate: u32,
    channels: usize,
    speed: f64,
    tracker: Option<Arc<dyn BeatTracking>>,
    vocal_reader: Option<Arc<SingingReader>>,
    wake: Weak<Sender<Command>>,
) -> Result<ScannedIntro, String> {
    let want_model = speed == 1.0;
    let want_music = want_model
        .then(|| vocal_reader.as_ref().map(|r| r.wants_stereo()))
        .flatten();
    let CollectedIntro {
        meter,
        tone,
        mel,
        music,
        frames,
    } = collect_intro(
        decoder,
        scratch,
        eof,
        rate,
        channels,
        speed,
        want_model && tracker.is_some(),
        want_music,
        None,
    )?;
    let modelling = want_model && frames > 0;
    let reader = vocal_reader.filter(|_| modelling);
    let vocal_ask = if let (Some(reader), Some(audio)) = (reader, music) {
        spawn_vocal_ask(
            reader,
            audio,
            frames,
            None,
            true,
            "vocal-intro",
            wake.clone(),
        )
    } else {
        None
    };
    if let (Some(tracker), Some(mut mel)) = (tracker.filter(|_| modelling), mel) {
        mel.finish();
        match spawn_beat_ask(
            tracker,
            mel.into_window(0),
            meter,
            frames,
            tone,
            0.0,
            None,
            true,
            "beat-intro",
            wake,
        ) {
            Ok(ask) => {
                return Ok(ScannedIntro {
                    analysis: None,
                    beat_ask: Some(ask),
                    vocal_ask,
                    frames,
                });
            }
            Err(analysis) => {
                return Ok(ScannedIntro {
                    analysis: Some(*analysis),
                    beat_ask: None,
                    vocal_ask,
                    frames,
                });
            }
        }
    }
    Ok(ScannedIntro {
        analysis: Some(meter.analysis(frames, None, None, tone)),
        beat_ask: None,
        vocal_ask,
        frames,
    })
}

fn scan_intro_worker(
    download: &Arc<Download>,
    mime: &str,
    speed: f64,
    skipped_frames: usize,
    tracker: &Arc<dyn BeatTracking>,
    cancel: &AtomicBool,
) -> Result<BeatReply, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("cancelled".to_owned());
    }
    let mut decoder = Decoder::open(download.reader(), mime)?;
    decoder.set_speed(speed);
    let (rate, channels) = (decoder.rate, decoder.channels);
    let ch = channels.max(1);
    let mut scratch = Vec::with_capacity(4_096 * ch);
    let mut rem_skip = skipped_frames;
    let mut eof = false;
    while rem_skip > 0 && !eof {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".to_owned());
        }
        scratch.clear();
        let decoded = decoder.decode_next(&mut scratch)?;
        let produced = scratch.len() / ch;
        let drop_n = produced.min(rem_skip);
        if drop_n > 0 {
            scratch.drain(..drop_n * ch);
            rem_skip -= drop_n;
        }
        if matches!(decoded, Decoded::EndOfStream) {
            eof = true;
        }
    }
    let CollectedIntro {
        meter,
        tone,
        mel,
        frames,
        ..
    } = collect_intro(
        &mut decoder,
        &mut scratch,
        eof,
        rate,
        channels,
        speed,
        true,
        None,
        Some(cancel),
    )?;
    let Some(mut mel) = mel.filter(|_| frames > 0) else {
        return Err("no intro frames for beat model".to_owned());
    };
    mel.finish();
    let seed = tracker.seed(&mel.into_window(0), cancel)?;
    let beats = seed.and_then(|s| s.beats(f64::from(rate), 0.0, frames));
    let seeded = beats.is_some();
    let analysis = meter.analysis(frames, beats, None, tone);
    Ok(BeatReply::Analysis {
        analysis,
        seeded,
        modelled: true,
    })
}

// Offloads intro re-scan and beat tracking onto a worker thread so the engine never blocks on I/O.
fn refresh_next_intro_beats(
    next: &mut Next,
    tracker: &Arc<dyn BeatTracking>,
    wake: Weak<Sender<Command>>,
) -> bool {
    if !next.is_automix || next.speed != 1.0 || next.intro_modelled || next.intro_ask.is_some() {
        return false;
    }
    let Some(opened) = &next.ready else {
        return false;
    };
    if !opened.intro_complete {
        return false;
    }
    let Some(fallback) = next.intro_analysis.take() else {
        return false;
    };
    let download = Arc::clone(&next.download);
    let mime = next.mime.clone();
    let speed = next.speed;
    let skipped_frames = opened.skipped_frames;
    let worker_tracker = Arc::clone(tracker);
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);
    if let Err(e) = thread::Builder::new()
        .name("beat-intro".into())
        .spawn(move || {
            let res = scan_intro_worker(
                &download,
                &mime,
                speed,
                skipped_frames,
                &worker_tracker,
                &worker_cancel,
            );
            let _ = tx.send(res);
            wake_engine(&wake);
        })
    {
        log::warn!("could not start beat-intro: {e}");
        next.intro_analysis = Some(fallback);
        return false;
    }
    next.intro_ask = Some(BeatAsk {
        meter: None,
        frames: fallback.frames,
        tone: None,
        start: 0.0,
        unseeded: Some(fallback),
        rx,
        cancel,
        sound_end: None,
        saveable: true,
    });
    true
}

fn scale_frames_u64(frames: u64, from: u32, to: u32) -> u64 {
    if from == to || from == 0 {
        return frames;
    }
    ((frames as f64) * f64::from(to) / f64::from(from))
        .round()
        .max(0.0) as u64
}

fn scale_analysis(analysis: &Analysis, from: u32, to: u32) -> Analysis {
    if from == to || from == 0 {
        analysis.clone()
    } else {
        analysis.scaled(f64::from(to) / f64::from(from))
    }
}

fn scale_tail_for_save(
    analysis: &Analysis,
    out_rate: u32,
    native_rate: u32,
    sound_end: Option<u64>,
) -> Analysis {
    let mut native = scale_analysis(analysis, out_rate, native_rate);
    // Cap 1-frame cross-rate rounding overshoot so short tracks match `TailAnalysis.end`.
    if out_rate != native_rate
        && let Some(end) = sound_end.and_then(|e| usize::try_from(e).ok())
        && native.frames > end
        && native.frames - end == 1
    {
        native.frames = end;
    }
    native
}

/// Queued track opening off the engine thread so decoding never blocks on network reads.
pub(super) struct Next {
    item_id: u64,
    from_copy: bool,
    pub(super) download: Arc<Download>,
    mime: String,
    loudness: f32,
    opened: Receiver<Result<Opened, String>>,
    pub(super) ready: Option<Opened>,
    hold: usize,
    fade: usize,
    curve: FadeCurve,
    // Output speed the intro was scanned at, so pending speed changes can't taint it.
    speed: f64,
    pub(super) is_automix: bool,
    sung: Sung,
    cache_key: Option<AutomixKey>,
    intro_analysis: Option<Analysis>,
    intro_modelled: bool,
    intro_ask: Option<BeatAsk>,
    intro_vocal_ask: Option<VocalAsk>,
    intro_vocals: Option<(Voice, MusicCues)>,
    tail_trimmed: bool,
    tail_analysis: Option<Analysis>,
    tail_modelled: bool,
    tail_ask: Option<BeatAsk>,
    tail_vocal_ask: Option<VocalAsk>,
    tail_vocals: Option<(Voice, MusicCues)>,
    /// Offset in `held` where `tail_analysis` frame 0 sits (decrements as `held` spills).
    tail_start_in_held: isize,
    /// Native frame index where the outgoing track's sound ends.
    tail_sound_end: Option<u64>,
}

impl Next {
    pub(super) fn beats_pending(&self) -> bool {
        self.intro_ask.is_some() || self.tail_ask.is_some()
    }

    pub(super) fn vocals_pending(&self) -> bool {
        self.intro_vocal_ask.is_some() || self.tail_vocal_ask.is_some()
    }

    pub(super) fn format_info(&self, opened: &Opened) -> TrackFormat {
        TrackFormat::from_decoded(
            self.item_id,
            &opened.decoder,
            &self.download,
            self.from_copy,
            self.loudness,
        )
    }
}

pub(super) struct Opened {
    decoder: Decoder,
    skipped_frames: usize,
    skip_frames: usize,
    lead: Vec<f32>,
    lead_eof: bool,
    skipped_secs: f64,
    all_silent: bool,
    intro: Option<Analysis>,
    intro_modelled: bool,
    intro_ask: Option<BeatAsk>,
    intro_vocal_ask: Option<VocalAsk>,
    intro_complete: bool,
}

/// Active Automix plan awaiting blend start (for live replanning) or in-flight beat/vocal tasks.
pub(super) struct PlannedAutomix {
    tail_ask: Option<BeatAsk>,
    tail_vocal_ask: Option<VocalAsk>,
    tail_key: Option<AutomixKey>,
    /// Outgoing tail analysis at `out_rate`.
    tail_analysis: Analysis,
    tail_modelled: bool,
    tail_sound_end: Option<u64>,
    /// Offset in `held` where `tail_analysis` frame 0 sits while pre-blend audio spills.
    tail_start_in_held: isize,
    tail_native_rate: u32,
    intro_ask: Option<BeatAsk>,
    intro_vocal_ask: Option<VocalAsk>,
    intro_key: Option<AutomixKey>,
    /// Incoming intro analysis at `intro_native_rate`.
    intro_analysis: Analysis,
    intro_modelled: bool,
    intro_native_rate: u32,
    sung: Sung,
    skipped_secs: f64,
    tail_end_secs: f64,
    loudness: f32,
    out_rate: u32,
    channels: usize,
    speed: f64,
    /// Cleared once the switch becomes audible so late answers only persist to cache.
    pub(super) can_replan: bool,
}

impl PlannedAutomix {
    pub(super) fn beats_pending(&self) -> bool {
        self.tail_ask.is_some() || self.intro_ask.is_some()
    }

    pub(super) fn vocals_pending(&self) -> bool {
        self.tail_vocal_ask.is_some() || self.intro_vocal_ask.is_some()
    }
}

enum FadeOrigin {
    Held(HeldPcm),
    Float(VecDeque<f32>),
}

impl FadeOrigin {
    fn len(&self) -> usize {
        match self {
            Self::Held(h) => h.len(),
            Self::Float(v) => v.len(),
        }
    }

    fn commit(&mut self, pos: usize) {
        match self {
            Self::Held(h) => h.drain_discard(pos),
            Self::Float(v) => {
                let drop_n = pos.min(v.len());
                v.drain(..drop_n);
                if v.is_empty() {
                    v.shrink_to_fit();
                }
            }
        }
    }

    fn pull(&self, pos: usize, dst: &mut Vec<f32>, max_samples: usize) -> usize {
        match self {
            Self::Held(h) => h.pull_f32(pos, dst, max_samples),
            Self::Float(v) => {
                let avail = v.len().saturating_sub(pos);
                let take = avail.min(max_samples);
                if take == 0 {
                    return 0;
                }
                let (a, b) = v.as_slices();
                if pos < a.len() {
                    let from_a = (a.len() - pos).min(take);
                    dst.extend_from_slice(&a[pos..pos + from_a]);
                    let rem = take - from_a;
                    if rem > 0 {
                        dst.extend_from_slice(&b[..rem]);
                    }
                } else {
                    let off = pos - a.len();
                    dst.extend_from_slice(&b[off..off + take]);
                }
                take
            }
        }
    }

    fn into_held(self) -> HeldPcm {
        match self {
            Self::Held(h) => h,
            Self::Float(v) => {
                let mut held = HeldPcm::new();
                let (a, b) = v.as_slices();
                held.extend_from_f32(a);
                held.extend_from_f32(b);
                held
            }
        }
    }
}

/// Outgoing audio mixed under the incoming track, dry or through an outgoing `Stretch` deck.
pub(super) struct Fade {
    /// Untouched outgoing tail from the blend start, kept whole until `switch_at` is heard.
    original: FadeOrigin,
    /// Sample offset into `original` already fed to the dry path or `outgoing_deck`.
    original_pos: usize,
    outgoing_deck: Option<Box<stretch::Reader>>,
    total_frames: usize,
    mixed_frames: usize,
    channels: usize,
    old_gain: f32,
    mixer: Mixer,
    old_buf: Vec<f32>,
    feed_buf: Vec<f32>,
}

impl Fade {
    pub(super) fn is_active(&self) -> bool {
        self.mixed_frames > 0
    }

    pub(super) fn remaining_frames(&self) -> usize {
        self.total_frames.saturating_sub(self.mixed_frames)
    }

    pub(super) fn remaining(&self) -> usize {
        self.remaining_frames() * self.channels
    }

    fn done(&self) -> bool {
        self.mixed_frames >= self.total_frames
    }

    /// Drops consumed outgoing samples once the switch is heard and can no longer be undone.
    fn commit(&mut self) {
        if self.original_pos > 0 {
            self.original.commit(self.original_pos);
            self.original_pos = 0;
        }
    }

    /// Copies up to `max_samples` from `original[original_pos..]` into `dst`, advancing `original_pos`.
    fn pull_original(&mut self, dst: &mut Vec<f32>, max_samples: usize) -> usize {
        let take = self.original.pull(self.original_pos, dst, max_samples);
        self.original_pos += take;
        take
    }

    /// Mixes the next outgoing frames under `samples` in place.
    fn mix(&mut self, samples: &mut [f32]) {
        let n_frames = (samples.len() / self.channels).min(self.remaining_frames());
        if n_frames == 0 {
            return;
        }
        let n_samples = n_frames * self.channels;
        self.old_buf.clear();
        self.old_buf.reserve(n_samples);

        if let Some(mut deck) = self.outgoing_deck.take() {
            let mut feed = std::mem::take(&mut self.feed_buf);
            while self.old_buf.len() < n_samples {
                if deck.render() > 0 {
                    let want = (n_samples - self.old_buf.len()) / self.channels;
                    deck.take_interleaved(&mut self.old_buf, want, self.channels);
                } else if deck.input_ended() {
                    self.old_buf.resize(n_samples, 0.0);
                    break;
                } else if self.original_pos < self.original.len() {
                    feed.clear();
                    self.pull_original(&mut feed, 4_096 * self.channels);
                    deck.append_interleaved(&feed, self.channels);
                } else {
                    deck.end_input();
                }
            }
            self.feed_buf = feed;
            self.outgoing_deck = Some(deck);
        } else {
            let mut tmp = std::mem::take(&mut self.old_buf);
            self.pull_original(&mut tmp, n_samples);
            tmp.resize(n_samples, 0.0);
            self.old_buf = tmp;
        }

        self.mixer
            .mix(&mut samples[..n_samples], &self.old_buf, self.old_gain);
        self.mixed_frames += n_frames;
    }
}

/// Cuts the queue to its next `secs` (short of any queued track), fades that out
/// and counts time on from `base_secs`; false when there was nothing to fade.
pub(super) fn fade_queue(output: &mut Output, secs: f64, base_secs: f64) -> bool {
    let channels = output.channels.max(1);
    let before = (output.switch_at).map_or(u64::MAX, |at| at.saturating_sub(output.frames_played));
    let frames = (output.samples.len() / channels)
        .min(samples_in(secs, output.rate, 1))
        .min(before.try_into().unwrap_or(usize::MAX));
    if frames == 0 {
        return false;
    }
    output.samples.truncate(frames * channels);
    let faded = output.samples.make_contiguous().chunks_exact_mut(channels);
    for (i, frame) in faded.enumerate() {
        let gain = equal_power(i as f32 / frames as f32).1;
        frame.iter_mut().for_each(|sample| *sample *= gain);
    }
    output.restart_clock(base_secs);
    true
}

/// Fades `tail` out under the samples queued from `from`, once they're all
/// there, then empties it.
pub(super) fn fade_under(
    samples: &mut VecDeque<f32>,
    from: usize,
    tail: &mut Vec<f32>,
    channels: usize,
) {
    if tail.is_empty() || samples.len() < from + tail.len() {
        return;
    }
    let frames = (tail.len() / channels) as f32;
    for (i, (sample, &old)) in samples.range_mut(from..).zip(tail.iter()).enumerate() {
        let (rise, fall) = equal_power((i / channels) as f32 / frames);
        *sample = *sample * rise + old * fall;
    }
    tail.clear();
}

/// Interleaved samples in `secs` of audio, in whole frames.
pub(super) fn samples_in(secs: f64, rate: u32, channels: usize) -> usize {
    (secs * f64::from(rate)) as usize * channels
}

fn to_spill(held: usize, hold: usize, queued: usize, low: usize, ahead: usize) -> usize {
    let short = low.saturating_sub(queued);
    let room = ahead.saturating_sub(queued).max(short);
    held.saturating_sub(hold.saturating_sub(short)).min(room)
}

/// Keeps the first `keep` samples of the device queue followed by `held`.
pub(super) fn keep_queued(held: &mut HeldPcm, samples: &mut VecDeque<f32>, keep: usize) {
    held.truncate(keep.saturating_sub(samples.len()));
    samples.truncate(keep);
}

fn to_spill_feeding(held: usize, hold: usize, queued: usize, low: usize, ahead: usize) -> usize {
    let short = low.saturating_sub(queued);
    let room = ahead.saturating_sub(queued).max(short);
    held.saturating_sub(hold).max(short).min(held).min(room)
}

pub(super) fn same_format(decoder: &Decoder, output: &Output) -> bool {
    decoder.rate == output.rate && decoder.channels == output.channels
}

/// Rejects destructive downsampling or >2x upsampling so odd-rate clips never degrade or bloat the queue.
pub(super) fn can_match_rate(native: u32, target: u32) -> bool {
    if native == target {
        return true;
    }
    if !(8_000..=384_000).contains(&native) || !(8_000..=384_000).contains(&target) {
        return false;
    }
    if native >= 44_100 && target < 44_100 {
        return false;
    }
    u64::from(target) <= u64::from(native) * 2
}

pub(super) fn can_match_format(decoder: &Decoder, output: &Output) -> bool {
    decoder.channels == output.channels
        && (1..=2).contains(&decoder.channels)
        && can_match_rate(decoder.rate, output.rate)
}

pub(super) fn is_silent(frame: &[f32]) -> bool {
    frame.iter().all(|s| s.abs() < SILENCE)
}

fn trailing_silent_in(samples: &[f32], channels: usize, limit: usize) -> usize {
    if channels == 0 || limit < channels {
        return 0;
    }
    samples
        .rchunks_exact(channels)
        .take(limit / channels)
        .take_while(|f| is_silent(f))
        .count()
        * channels
}

// Cuts up to `trim` trailing silent samples from `held`, returning how many were cut.
fn trim_silence(held: &mut HeldPcm, channels: usize, trim: usize) -> usize {
    let cut = held.trailing_silent(channels, trim);
    held.truncate(held.len() - cut);
    if held.is_empty() {
        held.clear();
    }
    cut
}

fn trim_lead(
    decoder: &mut Decoder,
    lead: &mut Vec<f32>,
    speed: f64,
) -> Result<(usize, f64, bool, bool), String> {
    let (rate, channels) = (decoder.rate, decoder.channels);
    let limit = samples_in(SILENCE_TRIM_SECS / speed, rate, 1);
    let mut skipped = 0;
    let mut ended = false;
    let mut saw_samples = false;
    while lead.is_empty() && skipped < limit {
        let decoded = decoder.decode_next(lead)?;
        if !lead.is_empty() {
            saw_samples = true;
        }
        let silent = lead
            .chunks_exact(channels)
            .take(limit - skipped)
            .take_while(|f| is_silent(f))
            .count();
        lead.drain(..silent * channels);
        skipped += silent;
        if matches!(decoded, Decoded::EndOfStream) {
            ended = true;
            break;
        }
    }
    while lead.is_empty() && !ended {
        let decoded = decoder.decode_next(lead)?;
        if !lead.is_empty() {
            saw_samples = true;
        }
        if matches!(decoded, Decoded::EndOfStream) {
            ended = true;
        }
    }
    let skipped_secs = skipped as f64 * speed / f64::from(rate);
    if ended && lead.is_empty() && saw_samples {
        if let Ok(reached) = decoder.seek(0.0) {
            return Ok((0, reached, true, false));
        }
        lead.resize(channels, 0.0);
        return Ok((skipped, skipped_secs, true, true));
    }
    Ok((skipped, skipped_secs, false, ended))
}

#[allow(clippy::too_many_arguments)]
fn open_next(
    download: Arc<Download>,
    mime: &str,
    transition: Transition,
    speed: f64,
    skip_silence: bool,
    cached_intro: Option<(Analysis, bool)>,
    tracker: Option<Arc<dyn BeatTracking>>,
    vocal_reader: Option<Arc<SingingReader>>,
    store: Option<Arc<dyn AutomixStore>>,
    cache_key: Option<AutomixKey>,
    wake: Weak<Sender<Command>>,
) -> Result<Opened, String> {
    let mut decoder = Decoder::open(download.reader(), mime)?;
    decoder.set_speed(speed);
    let (rate, channels) = (decoder.rate, decoder.channels);
    let need_intro = transition == Transition::Automix && cached_intro.is_none();
    let do_trim = transition != Transition::Gapless || skip_silence;
    if !do_trim && !need_intro {
        let (intro, intro_modelled) = match cached_intro {
            Some((cached, modelled)) if transition == Transition::Automix => {
                (Some(cached), modelled)
            }
            _ => (None, false),
        };
        return Ok(Opened {
            decoder,
            skipped_frames: 0,
            skip_frames: 0,
            lead: Vec::new(),
            lead_eof: false,
            skipped_secs: 0.0,
            all_silent: false,
            intro,
            intro_modelled,
            intro_ask: None,
            intro_vocal_ask: None,
            intro_complete: false,
        });
    }
    let mut scratch = Vec::with_capacity(4_096 * channels.max(1));
    let (mut skipped_frames, mut skipped_secs, all_silent, scan_eof) = if do_trim {
        trim_lead(&mut decoder, &mut scratch, speed)?
    } else {
        (0, 0.0, false, false)
    };
    if all_silent && scan_eof {
        skipped_frames = skipped_frames.saturating_sub(1);
        skipped_secs = skipped_frames as f64 * speed / f64::from(rate);
    }
    let (intro, intro_ask, intro_vocal_ask, intro_modelled, intro_complete) =
        if transition == Transition::Automix {
            if let Some((cached, modelled)) = cached_intro {
                (Some(cached), None, None, modelled, false)
            } else {
                let ScannedIntro {
                    analysis,
                    beat_ask: ask,
                    vocal_ask,
                    frames,
                } = scan_intro(
                    &mut decoder,
                    &mut scratch,
                    scan_eof,
                    rate,
                    channels,
                    speed,
                    tracker,
                    vocal_reader,
                    wake,
                )?;
                let modelling = speed == 1.0 && frames > 0;
                if let Some(ref a) = analysis
                    && modelling
                {
                    save_window(
                        store.as_ref(),
                        cache_key.as_ref(),
                        Window::Intro,
                        a,
                        None,
                        false,
                    );
                }
                (analysis, ask, vocal_ask, false, frames > 0)
            }
        } else {
            (None, None, None, false, false)
        };
    // Only reopen when `scan_intro` consumed up to 30 s; otherwise keep the live decoder
    // and drain the 1-packet `lead` residual first to avoid re-probing and re-decoding silence.
    let (decoder, skip_frames, lead, lead_eof) = if need_intro {
        drop(scratch);
        // Grab a fresh reader before dropping `decoder` so `state.readers` never dips to zero.
        let fresh_reader = download.reader();
        drop(decoder);
        let mut fresh = Decoder::open(fresh_reader, mime)?;
        fresh.set_speed(speed);
        (fresh, skipped_frames, Vec::new(), false)
    } else {
        let lead = if scratch.is_empty() {
            Vec::new()
        } else {
            scratch
        };
        (decoder, 0, lead, scan_eof)
    };
    Ok(Opened {
        decoder,
        skipped_frames,
        skip_frames,
        lead,
        lead_eof,
        skipped_secs,
        all_silent,
        intro,
        intro_modelled,
        intro_ask,
        intro_vocal_ask,
        intro_complete,
    })
}

fn needs_vocal_scan(analysis: &Analysis, reader: Option<&Arc<SingingReader>>) -> bool {
    let Some(reader) = reader else {
        return false;
    };
    analysis
        .cues
        .as_ref()
        .is_none_or(|c| c.detail < reader.detail())
}

impl Engine {
    fn automix_gain_ratio(&self, incoming_loudness: f32) -> f32 {
        let out_gain = self.shared.loudness();
        let in_gain = self.shared.correction(incoming_loudness);
        let ratio = in_gain / out_gain;
        if ratio > 0.0 && ratio.is_finite() {
            ratio
        } else {
            1.0
        }
    }

    pub(super) fn queue(
        &mut self,
        opening: Opening,
        download: Arc<Download>,
        transition: Transition,
        sung: Sung,
        cache_key: Option<AutomixKey>,
    ) {
        self.drop_next();
        let (rate, channels, speed) = {
            let output = self.shared.output.lock().unwrap();
            (output.rate, output.channels, output.speed)
        };
        let played = |secs: f64| samples_in(secs / speed, rate, channels);
        let hold = played(transition.hold_secs());
        let (fade, curve) = match transition {
            Transition::Crossfade(secs, curve) => (played(secs), curve),
            Transition::Gapless | Transition::Automix => (0, FadeCurve::EqualPower),
        };
        let tracker = (transition == Transition::Automix)
            .then(|| self.beat_tracker.clone())
            .flatten();
        let vocal_reader = (transition == Transition::Automix)
            .then(|| self.vocal_reader.clone())
            .flatten();
        let cached_intro = if transition == Transition::Automix && speed == 1.0 {
            cache_key.as_ref().and_then(|k| {
                let entry = self.automix_store.as_ref()?.get(&k.key, k.bytes)?;
                let intro = entry.fresh(tracker.is_some())?.intro?;
                if needs_vocal_scan(&intro, vocal_reader.as_ref()) {
                    return None;
                }
                let modelled = entry.fresh(true).and_then(|f| f.intro).is_some();
                Some((intro, modelled))
            })
        } else {
            None
        };
        let will_model_intro = tracker.is_some() && cached_intro.is_none() && speed == 1.0;
        let will_vocal_intro = vocal_reader.is_some() && cached_intro.is_none() && speed == 1.0;
        let (tx, opened) = mpsc::channel();
        let worker_download = Arc::clone(&download);
        let mime_for_worker = opening.mime.clone();
        let skip_silence = self.skip_silence;
        let store = self.automix_store.clone();
        let key_for_worker = cache_key.clone();
        let wake = self.shared.wake.clone();
        let spawned = thread::Builder::new()
            .name("next-track".into())
            .spawn(move || {
                let _ = tx.send(open_next(
                    worker_download,
                    &mime_for_worker,
                    transition,
                    speed,
                    skip_silence,
                    cached_intro,
                    tracker,
                    vocal_reader,
                    store,
                    key_for_worker,
                    wake.clone(),
                ));
                wake_engine(&wake);
            });
        if let Err(e) = spawned {
            log::warn!("could not open the next track: {e}");
            return;
        }
        if will_model_intro {
            self.note_beat_ask_started();
        }
        if will_vocal_intro {
            self.note_vocal_ask_started();
        }
        self.next = Some(Next {
            item_id: opening.item_id,
            from_copy: opening.from_copy,
            download,
            mime: opening.mime,
            loudness: loudness_gain(opening.loudness_db),
            opened,
            ready: None,
            hold,
            fade,
            curve,
            speed,
            is_automix: transition == Transition::Automix,
            sung,
            cache_key,
            intro_analysis: None,
            intro_modelled: false,
            intro_ask: None,
            intro_vocal_ask: None,
            intro_vocals: None,
            tail_trimmed: false,
            tail_analysis: None,
            tail_modelled: false,
            tail_ask: None,
            tail_vocal_ask: None,
            tail_vocals: None,
            tail_start_in_held: 0,
            tail_sound_end: None,
        });
    }

    pub(super) fn drop_next(&mut self) {
        let had_beats = self.beats_pending()
            || self
                .next
                .as_ref()
                .is_some_and(|n| n.is_automix && n.ready.is_none());
        let had_vocals = self.vocals_pending()
            || self
                .next
                .as_ref()
                .is_some_and(|n| n.is_automix && n.ready.is_none());
        self.undo_switch();
        self.next = None;
        self.sync_formats();
        if had_beats {
            self.note_beat_ask_finished();
        }
        if had_vocals {
            self.note_vocal_ask_finished();
        }
    }

    /// Refreshes sung spans and replans an unstarted Automix blend if already planned.
    pub(super) fn update_next_sung(&mut self, sung: Sung) {
        if let Some(next) = &mut self.next {
            if next.is_automix && next.sung != sung {
                next.sung = sung;
            }
            return;
        }
        let changed = if let Some(planned) = &mut self.planned_automix
            && planned.can_replan
            && planned.sung != sung
        {
            planned.sung = sung;
            true
        } else {
            false
        };
        if changed {
            self.replan_automix();
        }
    }

    fn drop_beat_asks(&mut self, keep_tail: bool) {
        if let Some(next) = &mut self.next {
            if let Some(ask) = next.intro_ask.take() {
                let mut fallback = ask.into_unseeded();
                if let Some((voice, cues)) = next.intro_vocals.take() {
                    fallback.update(None, Some(voice), Some(cues));
                }
                merge_analysis_into(&mut next.intro_analysis, fallback);
            }
            if let Some(ask) = next.tail_ask.take()
                && keep_tail
            {
                let mut fallback = ask.into_unseeded();
                if let Some((voice, cues)) = next.tail_vocals.take() {
                    fallback.update(None, Some(voice), Some(cues));
                }
                merge_analysis_into(&mut next.tail_analysis, fallback);
            }
        }
        if let Some(planned) = &mut self.planned_automix {
            planned.intro_ask = None;
            planned.tail_ask = None;
        }
        if self
            .planned_automix
            .as_ref()
            .is_some_and(|p| !p.can_replan && !p.vocals_pending())
        {
            self.planned_automix = None;
        }
    }

    fn drop_vocal_asks(&mut self) {
        if let Some(next) = &mut self.next {
            next.intro_vocal_ask = None;
            next.tail_vocal_ask = None;
        }
        if let Some(planned) = &mut self.planned_automix {
            planned.intro_vocal_ask = None;
            planned.tail_vocal_ask = None;
        }
        if self
            .planned_automix
            .as_ref()
            .is_some_and(|p| !p.can_replan && !p.beats_pending())
        {
            self.planned_automix = None;
        }
    }

    /// Installs or clears the neural vocal tracker, dropping asks made on the old one.
    pub(super) fn set_vocal_tracker(&mut self, tracker: Option<Arc<dyn VocalTracking>>) {
        let next_reader = tracker.map(|t| Arc::new(SingingReader::new(t)));
        let prev = std::mem::replace(&mut self.vocal_reader, next_reader);
        self.vocal_model_unload_at = None;
        self.drop_vocal_asks();
        if let Some(old) = prev {
            old.unload();
        }
        if let Some(reader) = &self.vocal_reader
            && let Some(next) = &mut self.next
            && next.is_automix
            && let Some(tail) = &next.tail_analysis
            && needs_vocal_scan(tail, Some(reader))
            && next.tail_ask.is_none()
            && next.tail_vocal_ask.is_none()
        {
            next.tail_analysis = None;
        }
    }

    /// Installs or clears the beat tracker, dropping asks made on the old one.
    pub(super) fn set_beat_tracker(&mut self, tracker: Option<Arc<dyn BeatTracking>>) {
        let prev = std::mem::replace(&mut self.beat_tracker, tracker);
        let same = crate::audio::same_tracker(&prev, &self.beat_tracker);
        if let Some(tracker) = self.beat_tracker.clone() {
            if !same && let Some(old) = prev {
                self.beat_model_unload_at = None;
                self.drop_beat_asks(false);
                old.unload();
            }
            let mut started = false;
            if let Some(next) = &mut self.next
                && next.is_automix
            {
                if !next.tail_modelled && next.tail_ask.is_none() {
                    next.tail_analysis = None;
                }
                started = refresh_next_intro_beats(next, &tracker, self.shared.wake.clone());
            }
            if started {
                self.note_beat_ask_started();
            }
        } else {
            self.beat_model_unload_at = None;
            self.drop_beat_asks(true);
            if let Some(old) = prev {
                old.unload();
            }
        }
    }

    pub(super) fn poll_next(&mut self) {
        let Some(next) = &mut self.next else {
            return;
        };
        if next.ready.is_none() {
            let error = match next.opened.try_recv() {
                Ok(Ok(mut opened)) => {
                    if !can_match_format(&opened.decoder, &self.shared.output.lock().unwrap()) {
                        next.hold = 0;
                    }
                    next.intro_analysis = opened.intro.take();
                    next.intro_modelled = opened.intro_modelled;
                    next.intro_ask = opened.intro_ask.take();
                    next.intro_vocal_ask = opened.intro_vocal_ask.take();
                    let mut started_beats = next.intro_ask.is_some();
                    let started_vocals = next.intro_vocal_ask.is_some();
                    let is_automix = next.is_automix;
                    next.ready = Some(opened);
                    if let Some(tracker) = &self.beat_tracker {
                        started_beats |=
                            refresh_next_intro_beats(next, tracker, self.shared.wake.clone());
                    }
                    if started_beats {
                        self.note_beat_ask_started();
                    } else if is_automix {
                        self.note_beat_ask_finished();
                    }
                    if started_vocals {
                        self.note_vocal_ask_started();
                    } else if is_automix {
                        self.note_vocal_ask_finished();
                    }
                    self.sync_formats();
                    return;
                }
                Ok(Err(e)) => e,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => "its opener stopped".to_owned(),
            };
            log::debug!("the next track did not open: {error}");
            let dropped = next.download.dropped();
            let is_automix = next.is_automix;
            self.next = None;
            self.sync_formats();
            if is_automix {
                self.note_beat_ask_finished();
                self.note_vocal_ask_finished();
            }
            (self.on_event)(PlayerEvent::NextFailed { dropped });
            return;
        }
        // Poll intro beat and vocal workers early so answers are ready before the tail ends.
        let rate = next.ready.as_ref().map_or(0, |o| o.decoder.rate);
        let (beat_done, vocal_done) = poll_intro_ask(next, rate, self.automix_store.as_ref());
        if beat_done {
            self.note_beat_ask_finished();
        }
        if vocal_done {
            self.note_vocal_ask_finished();
        }
    }

    /// Polls beat and vocal tasks still in flight after fallback, saving results and replanning.
    pub(super) fn poll_beats(&mut self) {
        let Some(mut planned) = self.planned_automix.take() else {
            return;
        };
        let mut changed_any = false;
        let mut finished_beats = false;
        let mut finished_vocals = false;
        if let Some(ask) = &mut planned.tail_ask
            && let Some((mut analysis, seeded, modelled)) = ask.try_finish(planned.out_rate)
        {
            analysis.update(
                None,
                planned.tail_analysis.voice,
                planned.tail_analysis.cues.clone(),
            );
            if planned.speed == 1.0 && ask.saveable {
                let native = scale_tail_for_save(
                    &analysis,
                    planned.out_rate,
                    planned.tail_native_rate,
                    ask.sound_end,
                );
                save_window(
                    self.automix_store.as_ref(),
                    planned.tail_key.as_ref(),
                    Window::Tail,
                    &native,
                    ask.sound_end,
                    modelled,
                );
            }
            planned.tail_analysis = analysis;
            planned.tail_modelled |= modelled;
            planned.tail_ask = None;
            changed_any |= seeded;
            finished_beats = true;
        }
        if let Some(found) = take_vocals(
            &mut planned.tail_vocal_ask,
            planned.out_rate,
            Some(&mut planned.tail_analysis),
            drop,
            |analysis, sound_end| {
                if planned.speed != 1.0 {
                    return;
                }
                let end = sound_end.or(planned.tail_sound_end);
                let native =
                    scale_tail_for_save(analysis, planned.out_rate, planned.tail_native_rate, end);
                save_window(
                    self.automix_store.as_ref(),
                    planned.tail_key.as_ref(),
                    Window::Tail,
                    &native,
                    end,
                    planned.tail_modelled,
                );
            },
        ) {
            changed_any |= found;
            finished_vocals = true;
        }
        if let Some(ask) = &mut planned.intro_ask
            && let Some((mut analysis, seeded, modelled)) =
                ask.try_finish(planned.intro_native_rate)
        {
            analysis.update(
                None,
                planned.intro_analysis.voice,
                planned.intro_analysis.cues.clone(),
            );
            if planned.speed == 1.0 && ask.saveable {
                save_window(
                    self.automix_store.as_ref(),
                    planned.intro_key.as_ref(),
                    Window::Intro,
                    &analysis,
                    None,
                    modelled,
                );
            }
            planned.intro_analysis = analysis;
            planned.intro_modelled |= modelled;
            planned.intro_ask = None;
            changed_any |= seeded;
            finished_beats = true;
        }
        if let Some(found) = take_vocals(
            &mut planned.intro_vocal_ask,
            planned.intro_native_rate,
            Some(&mut planned.intro_analysis),
            drop,
            |analysis, _| {
                if planned.speed == 1.0 {
                    save_window(
                        self.automix_store.as_ref(),
                        planned.intro_key.as_ref(),
                        Window::Intro,
                        analysis,
                        None,
                        planned.intro_modelled,
                    );
                }
            },
        ) {
            changed_any |= found;
            finished_vocals = true;
        }
        let keep = planned.can_replan || planned.beats_pending() || planned.vocals_pending();
        let should_replan = changed_any && planned.can_replan;
        if keep {
            self.planned_automix = Some(planned);
        }
        if finished_beats {
            self.note_beat_ask_finished();
        }
        if finished_vocals {
            self.note_vocal_ask_finished();
        }
        if should_replan {
            self.replan_automix();
        }
    }

    /// Replans an unheard Automix switch after late beats, vocal cues, lyrics, or gain changes.
    pub(super) fn replan_automix(&mut self) {
        let Some(planned) = self.planned_automix.as_ref() else {
            return;
        };
        if !planned.can_replan || self.previous.is_none() {
            return;
        }
        let channels = planned.channels;
        let can_replan = {
            let output = self.shared.output.lock().unwrap();
            let ch = channels.max(1);
            let queued = output.frames_played + (output.samples.len() / ch) as u64;
            let total_queued =
                output.frames_played + ((output.samples.len() + self.held.len()) / ch) as u64;
            !output.advanced
                && output
                    .switch_at
                    .is_some_and(|at| queued < at && total_queued == at)
                && self.fade.as_ref().is_none_or(|f| f.mixed_frames == 0)
        };
        if !can_replan {
            return;
        }
        if let Some(old_fade) = self.fade.take() {
            self.held.extend_held(old_fade.original.into_held());
        }
        if let Some(track) = &mut self.track {
            track.deck = None;
        }
        let out_rate = planned.out_rate;
        let held_frames = self.held.len() / channels;
        let per_song_sec = f64::from(out_rate) / planned.speed;
        let intro_for_plan =
            scale_analysis(&planned.intro_analysis, planned.intro_native_rate, out_rate);
        let voices = Voices::new(
            &planned.sung,
            &planned.tail_analysis,
            &intro_for_plan,
            planned.tail_end_secs,
            planned.skipped_secs,
            per_song_sec,
        );
        let gain_ratio = self.automix_gain_ratio(planned.loudness);
        let mix = automix::plan(
            &planned.tail_analysis,
            &intro_for_plan,
            per_song_sec,
            held_frames,
            &voices,
            stretch::Reader::RATES.contains(&f64::from(out_rate)),
            gain_ratio,
        );
        let start_in_held = (planned.tail_start_in_held + mix.start as isize)
            .clamp(0, held_frames as isize) as usize;
        let ResolvedBlend {
            frames: blend_frames,
            style,
            start_in_held,
            outgoing_deck,
            incoming_deck,
            incoming_curve,
        } = resolve_decks(
            mix.frames,
            mix.style,
            mix.decks.as_ref(),
            start_in_held,
            out_rate,
        );
        let original = if blend_frames > 0 {
            if start_in_held == 0 {
                std::mem::take(&mut self.held)
            } else {
                self.held.split_off(start_in_held * channels)
            }
        } else {
            HeldPcm::new()
        };
        let loudness = planned.loudness;
        let mut output = self.shared.output.lock().unwrap();
        let queued = ((output.samples.len() + self.held.len()) / channels) as u64;
        output.switch_at = Some(output.frames_played + queued);
        output.next_warp = incoming_curve.map(|curve| Warp {
            from: 0,
            until: blend_frames as u64,
            curve,
        });
        drop(output);
        self.blend = blend_frames as u64;
        if let Some(track) = &mut self.track {
            track.deck = incoming_deck;
        }
        if blend_frames > 0 {
            self.fade = Some(Fade {
                original: FadeOrigin::Held(original),
                original_pos: 0,
                outgoing_deck,
                total_frames: blend_frames,
                mixed_frames: 0,
                channels,
                old_gain: self.shared.loudness() / self.shared.correction(loudness),
                mixer: Mixer::new(blend_frames, style, out_rate, channels),
                old_buf: Vec::new(),
                feed_buf: Vec::new(),
            });
        }
        self.spill();
    }

    pub(super) fn try_switch(&mut self) {
        let finished = self.track.as_ref().is_some_and(|t| t.finished);
        let ready = self.next.as_ref().is_some_and(|n| n.ready.is_some());
        if !finished || !ready || self.previous.is_some() || self.ab_loop.is_some() {
            return;
        }
        let (matched, out_rate, out_channels, held_from, speed) = {
            let mut output = self.shared.output.lock().unwrap();
            let opened = self.next.as_ref().and_then(|n| n.ready.as_ref());
            let matched = opened.is_some_and(|o| can_match_format(&o.decoder, &output));
            if !matched && !(output.samples.is_empty() && self.held.is_empty()) {
                return;
            }
            if !matched && !output.reverb.close() {
                return;
            }
            let queued = (output.samples.len() / output.channels.max(1)) as u64;
            (
                matched,
                output.rate,
                output.channels,
                output.position_at(output.frames_played + queued),
                output.speed,
            )
        };

        let (next_native_rate, next_channels) = {
            let o = self.next.as_ref().unwrap().ready.as_ref().unwrap();
            (o.decoder.rate, o.decoder.channels)
        };
        let prev_native_rate = self.track.as_ref().map_or(out_rate, Track::native_rate);

        // For Automix at a matchable format, run tail analysis and wait for beat models while cushioned.
        if matched
            && self.next.as_ref().is_some_and(|n| n.is_automix)
            && !self.prepare_automix(
                out_rate,
                prev_native_rate,
                next_native_rate,
                out_channels,
                speed,
            )
        {
            return;
        }

        let Some(Next {
            item_id,
            from_copy,
            download,
            loudness,
            fade,
            curve,
            is_automix,
            sung,
            cache_key,
            intro_analysis,
            intro_modelled,
            mut intro_ask,
            intro_vocal_ask,
            intro_vocals,
            tail_analysis,
            tail_modelled,
            mut tail_ask,
            tail_vocal_ask,
            tail_vocals,
            tail_start_in_held,
            tail_sound_end,
            ready:
                Some(Opened {
                    decoder,
                    skipped_frames,
                    skip_frames,
                    lead,
                    lead_eof,
                    skipped_secs,
                    all_silent,
                    ..
                }),
            ..
        }) = self.next.take()
        else {
            return;
        };

        // Promote out of the upcoming cap now that the queued track is switching in.
        download.promote_from_upcoming(self.shared.paused.load(Ordering::Relaxed));

        let resampler = if matched && next_native_rate != out_rate {
            PlaybackResampler::new(next_native_rate, out_rate, out_channels)
        } else {
            None
        };
        let matched = matched && (next_native_rate == out_rate || resampler.is_some());

        let mut track = Track {
            decoder,
            download,
            item_id,
            from_copy,
            loudness_gain: loudness,
            resampler,
            finished: false,
            started: true,
            lead_trim: None,
            speed,
            all_silent,
            trimmed: false,
            spilled: false,
            skip_frames,
            lead,
            lead_eof,
            deck: None,
            cache_key: cache_key.clone(),
            decoded_frames: Some(skipped_frames as u64),
        };

        // Drop any post-switch cache worker before installing the next transition.
        self.planned_automix = None;

        if matched {
            let channels = out_channels;
            let held_frames = self.held.len() / channels;
            let tail_end_secs = held_from + (held_frames as f64 / f64::from(out_rate)) * speed;
            let (blend_frames, style, decks, start_in_held, planned_pair) = if is_automix {
                let mut tail =
                    tail_analysis.unwrap_or_else(|| tail_ask.as_mut().unwrap().unseeded().clone());
                if let Some((voice, cues)) = tail_vocals {
                    tail.update(None, Some(voice), Some(cues));
                }
                let mut intro = intro_analysis
                    .unwrap_or_else(|| intro_ask.as_mut().unwrap().unseeded().clone());
                if let Some((voice, cues)) = intro_vocals {
                    intro.update(None, Some(voice), Some(cues));
                }
                let intro_for_plan = scale_analysis(&intro, next_native_rate, out_rate);
                let per_song_sec = f64::from(out_rate) / speed;
                let voices = Voices::new(
                    &sung,
                    &tail,
                    &intro_for_plan,
                    tail_end_secs,
                    skipped_secs,
                    per_song_sec,
                );
                let gain_ratio = self.automix_gain_ratio(loudness);
                let mix = automix::plan(
                    &tail,
                    &intro_for_plan,
                    per_song_sec,
                    held_frames,
                    &voices,
                    stretch::Reader::RATES.contains(&f64::from(out_rate)),
                    gain_ratio,
                );
                let start = (tail_start_in_held + mix.start as isize).clamp(0, held_frames as isize)
                    as usize;
                (mix.frames, mix.style, mix.decks, start, Some((tail, intro)))
            } else if fade > 0 {
                let trim = samples_in(SILENCE_TRIM_SECS / speed, out_rate, channels);
                if !self
                    .track
                    .as_ref()
                    .is_some_and(|t| t.trimmed || t.all_silent)
                {
                    trim_silence(&mut self.held, channels, trim);
                }
                let held_frames = self.held.len() / channels;
                let frames = held_frames.min(fade / channels);
                (frames, Style::Fade(curve), None, held_frames - frames, None)
            } else {
                (0, Style::CROSSFADE, None, held_frames, None)
            };

            let ResolvedBlend {
                frames: blend_frames,
                style,
                start_in_held,
                outgoing_deck,
                incoming_deck,
                incoming_curve,
            } = resolve_decks(blend_frames, style, decks.as_ref(), start_in_held, out_rate);
            let original = if blend_frames > 0 {
                if start_in_held == 0 {
                    std::mem::take(&mut self.held)
                } else {
                    self.held.split_off(start_in_held * channels)
                }
            } else {
                HeldPcm::new()
            };
            track.deck = incoming_deck;

            let mut output = self.shared.output.lock().unwrap();
            let queued = ((output.samples.len() + self.held.len()) / channels) as u64;
            let switch_at = output.frames_played + queued;
            output.switch_at = Some(switch_at);
            output.reverb.closing = false;
            output.next_loudness = loudness;
            output.next_base_secs = skipped_secs;
            output.next_warp = incoming_curve.map(|curve| Warp {
                from: 0,
                until: blend_frames as u64,
                curve,
            });
            drop(output);

            self.blend = blend_frames as u64;
            if blend_frames > 0 {
                self.fade = Some(Fade {
                    original: FadeOrigin::Held(original),
                    original_pos: 0,
                    outgoing_deck,
                    total_frames: blend_frames,
                    mixed_frames: 0,
                    channels,
                    old_gain: self.shared.loudness() / self.shared.correction(loudness),
                    mixer: Mixer::new(blend_frames, style, out_rate, channels),
                    old_buf: Vec::new(),
                    feed_buf: Vec::new(),
                });
            }
            if let Some((tail, intro)) = planned_pair {
                let tail_key = self.track.as_ref().and_then(|t| t.cache_key.clone());
                self.planned_automix = Some(PlannedAutomix {
                    tail_ask,
                    tail_vocal_ask,
                    tail_key,
                    tail_analysis: tail,
                    tail_modelled,
                    tail_sound_end,
                    tail_start_in_held,
                    tail_native_rate: prev_native_rate,
                    intro_ask,
                    intro_vocal_ask,
                    intro_key: cache_key,
                    intro_analysis: intro,
                    intro_modelled,
                    intro_native_rate: next_native_rate,
                    sung,
                    skipped_secs,
                    tail_end_secs,
                    loudness,
                    out_rate,
                    channels,
                    speed,
                    can_replan: true,
                });
            }
            self.previous = self.track.replace(track);
            self.sync_formats();
        } else {
            self.held.clear();
            self.open_stream_or_wait(next_native_rate, next_channels);
            self.shared.output.lock().unwrap().reset(skipped_secs);
            self.shared.set_loudness(loudness);
            self.blend = 0;
            self.track = Some(track);
            self.sync_formats();
            self.became_audible();
        }
        self.spill();
    }

    /// Trims tail silence, kicks off tail analysis/beat-model, and returns whether ready to plan.
    fn prepare_automix(
        &mut self,
        out_rate: u32,
        prev_native_rate: u32,
        next_native_rate: u32,
        channels: usize,
        speed: f64,
    ) -> bool {
        let trim = samples_in(SILENCE_TRIM_SECS / speed, out_rate, channels);
        let already_trimmed = self
            .track
            .as_ref()
            .is_some_and(|t| t.trimmed || t.all_silent);
        let track_decoded = self.track.as_ref().and_then(|t| t.decoded_frames);
        let track_key = self.track.as_ref().and_then(|t| t.cache_key.clone());

        let next = self.next.as_mut().unwrap();
        if !next.tail_trimmed {
            let cut = if already_trimmed {
                0
            } else {
                trim_silence(&mut self.held, channels, trim)
            };
            next.tail_trimmed = true;
            let cut_native = scale_frames_u64((cut / channels) as u64, out_rate, prev_native_rate);
            next.tail_sound_end = track_decoded.map(|total| total.saturating_sub(cut_native));
        }

        let mut spawned_tail_beats = false;
        let mut spawned_tail_vocals = false;
        if next.tail_analysis.is_none() && next.tail_ask.is_none() {
            let held_frames = self.held.len() / channels;
            let full_tail_out = samples_in(automix::TAIL_SECS / speed, out_rate, 1);
            let full_tail_native = samples_in(automix::TAIL_SECS / speed, prev_native_rate, 1);
            let held_native = scale_frames_u64(held_frames as u64, out_rate, prev_native_rate);
            let tol = u64::from(prev_native_rate != out_rate);
            let tail_end_is_whole = next
                .tail_sound_end
                .is_some_and(|end| end.abs_diff(held_native) <= tol);
            let saveable = speed == 1.0
                && held_frames > 0
                && (held_frames >= full_tail_out || tail_end_is_whole);
            let modelling = self.beat_tracker.is_some() && speed == 1.0 && held_frames > 0;
            let vocal_modelling = self.vocal_reader.is_some() && speed == 1.0 && held_frames > 0;

            let cached = if speed == 1.0 {
                track_key.as_ref().and_then(|k| {
                    let entry = self.automix_store.as_ref()?.get(&k.key, k.bytes)?;
                    let t = entry.fresh(modelling)?.tail?;
                    let whole_tail =
                        t.analysis.frames >= full_tail_native || t.end == t.analysis.frames as u64;
                    if !whole_tail || needs_vocal_scan(&t.analysis, self.vocal_reader.as_ref()) {
                        return None;
                    }
                    let scaled = scale_analysis(&t.analysis, prev_native_rate, out_rate);
                    let tail_modelled = entry.fresh(true).and_then(|f| f.tail).is_some();
                    (scaled.frames <= held_frames).then_some((scaled, tail_modelled))
                })
            } else {
                None
            };

            if let Some((cached, tail_modelled)) = cached {
                next.tail_start_in_held = held_frames as isize - cached.frames as isize;
                next.tail_analysis = Some(cached);
                next.tail_modelled = tail_modelled;
            } else {
                let mut meter = Meter::new(out_rate, held_frames, speed);
                let mut tone = ToneMeter::new(f64::from(out_rate));
                let tracker = self.beat_tracker.clone().filter(|_| modelling);
                let vocal_reader = self.vocal_reader.clone().filter(|_| vocal_modelling);
                let raw_first = (held_frames as f64 / f64::from(out_rate) * BeatMel::FRAMES_PER_SEC)
                    as isize
                    + 1
                    - BeatMel::WINDOW_FRAMES as isize;
                // Keep 2 mel frames (~40 ms) before the 30 s window so STFT and resampler warm up cleanly.
                let mel_skip = if raw_first > 2 {
                    ((raw_first - 2) as f64 * f64::from(out_rate) / BeatMel::FRAMES_PER_SEC).floor()
                        as usize
                } else {
                    0
                }
                .min(held_frames);
                let mel_frames = held_frames - mel_skip;
                let mut mel = tracker.as_ref().and_then(|_| {
                    BeatMel::new(f64::from(out_rate), mel_frames as f64 / f64::from(out_rate))
                });
                let mut music = vocal_reader.as_ref().and_then(|reader| {
                    MusicSamples::new(
                        f64::from(out_rate),
                        held_frames,
                        reader.wants_stereo() && channels == 2,
                    )
                });
                let mut mono = Vec::new();
                let mut left = Vec::new();
                feed_meters_held(
                    &self.held, channels, mel_skip, &mut mono, &mut left, &mut meter, &mut tone,
                    &mut mel, &mut music,
                );
                let tone = tone.and_then(|tm| tm.tone());
                next.tail_start_in_held = 0;
                next.tail_modelled = false;
                if let (Some(reader), Some(music)) = (vocal_reader, music)
                    && let Some(audio) = music.finish(held_frames)
                {
                    next.tail_vocal_ask = spawn_vocal_ask(
                        reader,
                        audio,
                        held_frames,
                        next.tail_sound_end,
                        saveable,
                        "vocal-tail",
                        self.shared.wake.clone(),
                    );
                    spawned_tail_vocals = next.tail_vocal_ask.is_some();
                }
                let fallback = if let (Some(tracker), Some(mut mel)) = (tracker, mel) {
                    mel.finish();
                    let local_first = (mel_frames as f64 / f64::from(out_rate)
                        * BeatMel::FRAMES_PER_SEC) as isize
                        + 1
                        - BeatMel::WINDOW_FRAMES as isize;
                    let start = mel_skip as f64
                        + local_first as f64 * f64::from(out_rate) / BeatMel::FRAMES_PER_SEC;
                    let window = mel.into_window(local_first);
                    match spawn_beat_ask(
                        tracker,
                        window,
                        meter,
                        held_frames,
                        tone,
                        start,
                        next.tail_sound_end,
                        saveable,
                        "beat-tail",
                        self.shared.wake.clone(),
                    ) {
                        Ok(ask) => {
                            next.tail_ask = Some(ask);
                            spawned_tail_beats = true;
                            None
                        }
                        Err(analysis) => Some(*analysis),
                    }
                } else {
                    Some(meter.analysis(held_frames, None, None, tone))
                };
                if let Some(analysis) = fallback {
                    if saveable {
                        let native = scale_tail_for_save(
                            &analysis,
                            out_rate,
                            prev_native_rate,
                            next.tail_sound_end,
                        );
                        save_window(
                            self.automix_store.as_ref(),
                            track_key.as_ref(),
                            Window::Tail,
                            &native,
                            next.tail_sound_end,
                            false,
                        );
                    }
                    next.tail_analysis = Some(analysis);
                }
            }
        }

        let mut finished_beats = false;
        let mut finished_vocals = false;
        if let Some(ask) = &mut next.tail_ask
            && let Some((mut analysis, _, modelled)) = ask.try_finish(out_rate)
        {
            if let Some((voice, cues)) = next.tail_vocals.take() {
                analysis.update(None, Some(voice), Some(cues));
            }
            if ask.saveable {
                let native =
                    scale_tail_for_save(&analysis, out_rate, prev_native_rate, ask.sound_end);
                save_window(
                    self.automix_store.as_ref(),
                    track_key.as_ref(),
                    Window::Tail,
                    &native,
                    ask.sound_end,
                    modelled,
                );
            }
            merge_analysis_into(&mut next.tail_analysis, analysis);
            next.tail_modelled |= modelled;
            next.tail_ask = None;
            finished_beats = true;
        }
        finished_vocals |= take_vocals(
            &mut next.tail_vocal_ask,
            out_rate,
            next.tail_analysis.as_mut(),
            |vocals| next.tail_vocals = Some(vocals),
            |analysis, sound_end| {
                let end = sound_end.or(next.tail_sound_end);
                let native = scale_tail_for_save(analysis, out_rate, prev_native_rate, end);
                save_window(
                    self.automix_store.as_ref(),
                    track_key.as_ref(),
                    Window::Tail,
                    &native,
                    end,
                    next.tail_modelled,
                );
            },
        )
        .is_some();
        let (intro_beat_done, intro_vocal_done) =
            poll_intro_ask(next, next_native_rate, self.automix_store.as_ref());
        finished_beats |= intro_beat_done;
        finished_vocals |= intro_vocal_done;

        // Wait for beat and vocal answers while `held` still exceeds the 30 s blend window.
        let min_room = samples_in(automix::TAIL_SECS / speed, out_rate, 1);
        let held_frames = self.held.len() / channels;
        let ready = !((next.beats_pending() || next.vocals_pending()) && held_frames > min_room);
        if finished_beats && !self.beats_pending() {
            self.note_beat_ask_finished();
        } else if spawned_tail_beats {
            self.note_beat_ask_started();
        }
        if finished_vocals && !self.vocals_pending() {
            self.note_vocal_ask_finished();
        } else if spawned_tail_vocals {
            self.note_vocal_ask_started();
        }
        ready
    }

    /// Undoes an unheard switch, restoring the original outgoing tail verbatim.
    pub(super) fn undo_switch(&mut self) -> bool {
        if self.previous.is_none() {
            return false;
        }
        let mut output = self.shared.output.lock().unwrap();
        if output.advanced {
            return false;
        }
        let switched = std::mem::replace(&mut self.track, self.previous.take());
        self.blend = 0;
        let had_beats = self
            .planned_automix
            .as_ref()
            .is_some_and(PlannedAutomix::beats_pending);
        let had_vocals = self
            .planned_automix
            .as_ref()
            .is_some_and(PlannedAutomix::vocals_pending);
        self.planned_automix = None;
        let channels = output.channels;
        if let Some(at) = output.switch_at.take() {
            let frames = at.saturating_sub(output.frames_played) as usize;
            keep_queued(&mut self.held, &mut output.samples, frames * channels);
            output.next_warp = None;
        }
        drop(output);
        if had_beats {
            self.note_beat_ask_finished();
        }
        if had_vocals {
            self.note_vocal_ask_finished();
        }
        if let Some(switched) = switched
            && !self
                .track
                .as_ref()
                .is_some_and(|t| Arc::ptr_eq(&t.download, &switched.download))
        {
            switched.download.cancel();
        }
        if let Some(fade) = self.fade.take() {
            self.held.extend_held(fade.original.into_held());
        } else if self.held.is_empty() {
            self.held.clear();
        }
        true
    }

    pub(super) fn check_advanced(&mut self) {
        let (advanced, played) = {
            let mut output = self.shared.output.lock().unwrap();
            (std::mem::take(&mut output.advanced), output.frames_played)
        };
        if advanced {
            self.previous = None;
            let drop_plan = if let Some(planned) = &mut self.planned_automix {
                planned.can_replan = false;
                !planned.beats_pending() && !planned.vocals_pending()
            } else {
                false
            };
            if drop_plan {
                self.planned_automix = None;
            }
            if self.fade.as_ref().is_some_and(Fade::done) {
                self.fade = None;
            } else if let Some(fade) = &mut self.fade {
                fade.commit();
            }
            self.sync_formats();
            self.became_audible();
        }
        if self.blend > 0 && self.previous.is_none() && played >= self.blend {
            self.blend = 0;
            self.set_speed(self.speed);
        }
    }

    fn next_hold(&self) -> usize {
        self.next.as_ref().map_or(0, |n| n.hold)
    }

    fn silence_hold(&self) -> usize {
        if !self.skip_silence {
            return 0;
        }
        let Some(track) = self.track.as_ref().filter(|t| !t.finished && !t.all_silent) else {
            return 0;
        };
        samples_in(
            SILENCE_TRIM_SECS / track.speed,
            track.output_rate(),
            track.decoder.channels,
        )
    }

    pub(super) fn hold(&self) -> usize {
        // A loop never reaches the end, so there's no tail to hold back.
        if self.ab_loop.is_some() {
            return 0;
        }
        self.next_hold().max(self.silence_hold())
    }

    fn note_spilled(&mut self) {
        let first = self.track.as_mut().is_some_and(|t| {
            t.spilled = true;
            !std::mem::replace(&mut t.started, true)
        });
        if first {
            (self.on_event)(PlayerEvent::Started);
        }
    }

    pub(super) fn push_with_trim(
        &mut self,
        samples: &mut [f32],
        channels: usize,
        trim: Option<usize>,
    ) {
        if !samples.is_empty()
            && let Some(Skip::Into(start, loudness)) = self.skip
        {
            self.skip = None;
            let len = if let Some(trim) = trim {
                let cut = trailing_silent_in(samples, channels, trim);
                if cut < samples.len() {
                    samples.len() - cut
                } else {
                    samples.len()
                }
            } else {
                samples.len()
            };
            self.push_under_skip(&mut samples[..len], start, loudness);
            self.note_spilled();
            return;
        }
        self.mix_fade(samples);
        let hold = self.hold();
        if trim.is_none() && self.held.is_empty() && hold == 0 {
            let mut output = self
                .shared
                .output
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            output.samples.extend(samples.iter());
            drop(output);
            if !samples.is_empty() {
                self.note_spilled();
            }
        } else if trim.is_none() && self.held.is_empty() && self.next_hold() == 0 {
            let (direct, past_switch) = {
                let mut output = self
                    .shared
                    .output
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let (rate, ch) = if output.rate > 0 {
                    (output.rate, output.channels)
                } else if let Some(track) = &self.track {
                    (track.output_rate(), track.decoder.channels)
                } else {
                    (output.rate, output.channels)
                };
                let low = samples_in(LOW_WATER_SECS, rate, ch);
                let direct = samples.len().min(low.saturating_sub(output.samples.len()));
                if direct > 0 {
                    output.samples.extend(&samples[..direct]);
                }
                let past_switch = direct > 0
                    && output.switch_at.is_none_or(|at| {
                        output.frames_played + (output.samples.len() / ch.max(1)) as u64 > at
                    });
                (direct, past_switch)
            };
            if past_switch {
                self.note_spilled();
            }
            let rest = &samples[direct..];
            if !rest.is_empty() {
                self.held.extend_from_f32(rest);
                self.spill();
            }
        } else {
            self.held.extend_from_f32(samples);
            if let Some(trim) = trim {
                self.trim_held_tail(channels, trim);
            }
            self.spill();
        }
    }

    pub(super) fn trim_held_tail(&mut self, channels: usize, trim: usize) {
        let prev_held = if self.previous.is_some() {
            let output = self
                .shared
                .output
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            output.switch_at.map_or(0, |at| {
                let before = at.saturating_sub(output.frames_played) as usize * channels;
                before.saturating_sub(output.samples.len())
            })
        } else {
            0
        };
        let own_held = self.held.len().saturating_sub(prev_held);
        let limit = trim.min(own_held);
        if limit < channels {
            return;
        }
        let cut = self.held.trailing_silent(channels, limit);
        let spilled = self.track.as_ref().is_some_and(|t| t.spilled);
        if !spilled && cut == own_held {
            return;
        }
        self.held.truncate(self.held.len() - cut);
        if self.held.is_empty() {
            self.held.clear();
        }
    }

    fn mix_fade(&mut self, samples: &mut [f32]) {
        if let Some(fade) = &mut self.fade {
            fade.mix(samples);
            if fade.done() {
                if let Some(track) = &mut self.track {
                    track.leave_deck();
                }
                if self.previous.is_none() {
                    self.fade = None;
                } else {
                    // Drop the outgoing stretch deck early; keep `original` until switch is heard.
                    fade.outgoing_deck = None;
                }
            } else if self.previous.is_none() {
                // Switch is already audible (or a skip fade): evict consumed outgoing blocks now.
                fade.commit();
            }
        }
    }

    pub(super) fn spill(&mut self) {
        if !self.held.is_empty() {
            let next_hold = self.next_hold();
            let hold = match &self.track {
                Some(t) if t.finished => self.hold().min(self.held.len()),
                _ => self.hold(),
            };
            let mut output = self
                .shared
                .output
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let (rate, channels) = if output.rate > 0 {
                (output.rate, output.channels)
            } else if let Some(track) = &self.track {
                (track.output_rate(), track.decoder.channels)
            } else {
                (output.rate, output.channels)
            };
            let low = samples_in(LOW_WATER_SECS, rate, channels);
            let ahead = samples_in(BUFFER_AHEAD_SECS, rate, channels);
            let n = if next_hold > 0 {
                to_spill(self.held.len(), hold, output.samples.len(), low, ahead)
            } else {
                to_spill_feeding(self.held.len(), hold, output.samples.len(), low, ahead)
            };
            self.held.drain_into_deque(n, &mut output.samples);
            let past_switch = n > 0
                && output.switch_at.is_none_or(|at| {
                    output.frames_played + (output.samples.len() / channels.max(1)) as u64 > at
                });
            drop(output);
            if n > 0 {
                let drained_frames = (n / channels.max(1)) as isize;
                if let Some(next) = &mut self.next
                    && next.tail_trimmed
                {
                    next.tail_start_in_held -= drained_frames;
                }
                if let Some(planned) = &mut self.planned_automix
                    && planned.can_replan
                    && self.previous.is_some()
                {
                    planned.tail_start_in_held -= drained_frames;
                }
                if let Some(prev) = &mut self.previous
                    && !std::mem::replace(&mut prev.started, true)
                {
                    (self.on_event)(PlayerEvent::Started);
                }
                if past_switch {
                    self.note_spilled();
                }
            }
        }
        if self.held.is_empty() {
            self.held.clear();
        }
    }

    pub(super) fn fade_out(&mut self) {
        let faded = fade_queue(&mut self.shared.output.lock().unwrap(), SKIP_FADE_SECS, 0.0);
        if faded {
            let had_beats = self.beats_pending()
                || self
                    .next
                    .as_ref()
                    .is_some_and(|n| n.is_automix && n.ready.is_none());
            self.drop_tracks();
            if had_beats {
                self.note_beat_ask_finished();
            }
            self.skip = Some(Skip::Fading);
        } else {
            self.clear();
        }
    }

    fn push_under_skip(&mut self, samples: &mut [f32], start: f64, loudness: f32) {
        let (rate, channels) = {
            let output = self.shared.output.lock().unwrap();
            (output.rate, output.channels)
        };
        let mut tail = Vec::with_capacity(samples_in(SKIP_FADE_SECS, rate, channels));
        let mut output = self.shared.output.lock().unwrap();
        let old_gain = self.shared.loudness() / self.shared.correction(loudness);
        self.shared.set_loudness(loudness);
        if output.samples.is_empty() {
            output.reset(start);
        } else {
            tail.extend(output.samples.drain(..));
            // A tail the device mostly played still gets a full ramp in, padded with silence.
            tail.resize(
                tail.len().max(samples_in(SEEK_FADE_SECS, rate, channels)),
                0.0,
            );
            output.base_secs = start;
            output.frames_played = 0;
            output.gain /= old_gain;
            let frames = tail.len() / channels;
            self.fade
                .insert(Fade {
                    original: FadeOrigin::Float(tail.into()),
                    original_pos: 0,
                    outgoing_deck: None,
                    total_frames: frames,
                    mixed_frames: 0,
                    channels,
                    old_gain,
                    mixer: Mixer::new(frames, Style::CROSSFADE, rate, channels),
                    old_buf: Vec::new(),
                    feed_buf: Vec::new(),
                })
                .mix(samples);
        }
        output.samples.extend(samples.iter());
    }

    fn became_audible(&self) {
        let Some(download) = self.track.as_ref().map(|t| Arc::clone(&t.download)) else {
            return;
        };
        download.promote_from_upcoming(self.shared.paused.load(Ordering::Relaxed));
        {
            let mut next = self.shared.next_download.lock().unwrap();
            if next.as_ref().is_some_and(|n| Arc::ptr_eq(n, &download)) {
                *next = None;
            }
        }
        *self.shared.download.lock().unwrap() = Some(download);
        (self.on_event)(PlayerEvent::Advanced);
    }
}

struct ResolvedBlend {
    frames: usize,
    style: Style,
    start_in_held: usize,
    outgoing_deck: Option<Box<stretch::Reader>>,
    incoming_deck: Option<Box<IncomingDeck>>,
    incoming_curve: Option<Stretch>,
}

/// Opens both stretch decks together, or falls back to a short crossfade if a deck fails to open.
fn resolve_decks(
    blend_frames: usize,
    style: Style,
    decks: Option<&automix::Decks>,
    start_in_held: usize,
    rate: u32,
) -> ResolvedBlend {
    if blend_frames == 0 || decks.is_none() {
        return ResolvedBlend {
            frames: blend_frames,
            style,
            start_in_held,
            outgoing_deck: None,
            incoming_deck: None,
            incoming_curve: None,
        };
    }
    let (outgoing_deck, incoming_deck, incoming_curve) = open_decks(decks, rate);
    if outgoing_deck.is_some() && incoming_deck.is_some() {
        return ResolvedBlend {
            frames: blend_frames,
            style,
            start_in_held,
            outgoing_deck,
            incoming_deck,
            incoming_curve,
        };
    }
    let covered = decks.map_or(blend_frames, |d| {
        d.outgoing.song_frames(blend_frames as f64).round().max(0.0) as usize
    });
    let short = covered.min((0.5 * f64::from(rate)) as usize);
    let deferred = start_in_held + covered - short;
    ResolvedBlend {
        frames: short,
        style: Style::CROSSFADE,
        start_in_held: deferred,
        outgoing_deck: None,
        incoming_deck: None,
        incoming_curve: None,
    }
}

/// Opens both stretch decks together, or neither if `rate` is outside Stretch's 16..=384 kHz range.
fn open_decks(
    decks: Option<&automix::Decks>,
    rate: u32,
) -> (
    Option<Box<stretch::Reader>>,
    Option<Box<IncomingDeck>>,
    Option<Stretch>,
) {
    let Some(decks) = decks else {
        return (None, None, None);
    };
    let Some(out) = stretch::Reader::new(decks.outgoing.clone(), f64::from(rate)) else {
        return (None, None, None);
    };
    let Some(into) = IncomingDeck::new(decks.incoming.clone(), rate) else {
        return (None, None, None);
    };
    (
        Some(Box::new(out)),
        Some(Box::new(into)),
        Some(decks.incoming.clone()),
    )
}

#[cfg(test)]
mod tests {
    use std::{
        f32::consts::FRAC_PI_2,
        path::{Path, PathBuf},
        sync::Mutex,
        time::Duration,
    };

    use super::*;
    use crate::audio::{Shared, output::fill, stretch::most_out};
    use crate::settings::AutomixMemory;

    fn track(name: &str, seed: u32, secs: f64) -> (PathBuf, Vec<f32>) {
        let mut noise = super::super::automix::tests::white(seed);
        let samples: Vec<f32> = (0..(secs * 8_000.0) as usize).map(|_| noise()).collect();
        written_at(name, &samples, 8_000, 1)
    }

    fn clicks_at(name: &str, bpm: f64, secs: f64, rate: u32) -> (PathBuf, Vec<f32>) {
        let period = 60.0 / bpm * f64::from(rate);
        let width = 0.005 * f64::from(rate);
        let offset = 0.125 * f64::from(rate);
        let samples: Vec<f32> = (0..(secs * f64::from(rate)) as usize)
            .flat_map(|i| {
                let s = if (i as f64 - offset).rem_euclid(period) < width {
                    0.8
                } else {
                    0.002
                };
                [s, s / 2.0]
            })
            .collect();
        written_at(name, &samples, rate, 2)
    }

    fn written(name: &str, samples: &[f32], channels: u16) -> (PathBuf, Vec<f32>) {
        written_at(name, samples, 8_000, channels)
    }

    fn written_at(name: &str, samples: &[f32], rate: u32, channels: u16) -> (PathBuf, Vec<f32>) {
        let path = std::env::temp_dir().join(format!("lily-{name}-{}.wav", std::process::id()));
        crate::local::tests::write_wav(&path, samples, rate, channels);
        let mut decoder = Decoder::open(Download::open(path.clone()).reader(), "").unwrap();
        let mut decoded = Vec::new();
        while let Ok(Decoded::Samples) = decoder.decode_next(&mut decoded) {}
        (path, decoded)
    }

    fn test_opening(
        item_id: u64,
        from_copy: bool,
        loudness_db: Option<f32>,
        start_at: f64,
    ) -> Opening {
        Opening {
            item_id,
            from_copy,
            mime: String::new(),
            loudness_db,
            start_at,
        }
    }

    struct Run {
        engine: Engine,
        shared: Arc<Shared>,
        events: Arc<Mutex<Vec<String>>>,
        heard: Vec<f32>,
    }

    impl Run {
        fn new(first: &Path) -> Self {
            Self::new_cached(first, None)
        }

        fn new_cached(first: &Path, cache_key: Option<AutomixKey>) -> Self {
            let download = Download::open(first.to_owned());
            let decoder = Decoder::open(download.reader(), "").unwrap();
            let shared = Arc::new(Shared::default());
            {
                let mut output = shared.output.lock().unwrap();
                (output.rate, output.channels, output.gain, output.loaded) =
                    (decoder.rate, decoder.channels, 1.0, true);
            }
            let events = Arc::new(Mutex::new(Vec::new()));
            let log = Arc::clone(&events);
            let on_event = move |e: PlayerEvent| log.lock().unwrap().push(format!("{e:?}"));
            let (_, rx) = mpsc::channel();
            let mut engine = Engine::new(rx, Arc::clone(&shared), Box::new(on_event));
            *shared.download.lock().unwrap() = Some(Arc::clone(&download));
            engine.track = Some(Track {
                decoder,
                download,
                item_id: 0,
                from_copy: false,
                loudness_gain: 1.0,
                resampler: None,
                finished: false,
                started: false,
                lead_trim: None,
                speed: 1.0,
                all_silent: false,
                trimmed: false,
                spilled: false,
                skip_frames: 0,
                lead: Vec::new(),
                lead_eof: false,
                deck: None,
                cache_key,
                decoded_frames: Some(0),
            });
            engine.sync_formats();
            Self {
                engine,
                shared,
                events,
                heard: Vec::new(),
            }
        }

        fn queue(&mut self, next: &Path, transition: Transition, loudness_db: Option<f32>) {
            self.queue_cached(next, transition, loudness_db, None);
        }

        fn queue_cached(
            &mut self,
            next: &Path,
            transition: Transition,
            loudness_db: Option<f32>,
            cache_key: Option<AutomixKey>,
        ) {
            self.start_opening_cached(next, transition, loudness_db, cache_key);
            self.open();
        }

        fn start_opening(&mut self, next: &Path, transition: Transition, loudness_db: Option<f32>) {
            self.start_opening_cached(next, transition, loudness_db, None);
        }

        fn start_opening_cached(
            &mut self,
            next: &Path,
            transition: Transition,
            loudness_db: Option<f32>,
            cache_key: Option<AutomixKey>,
        ) {
            let opening = test_opening(0, false, loudness_db, 0.0);
            self.engine.queue(
                opening,
                Download::open(next.to_owned()),
                transition,
                Sung::default(),
                cache_key,
            );
        }

        fn open(&mut self) {
            while self.engine.next.as_ref().is_some_and(|n| n.ready.is_none()) {
                self.engine.poll_next();
                thread::sleep(Duration::from_millis(1));
            }
        }

        fn play(&mut self, stop: impl Fn(&Engine, usize) -> bool) {
            let (rate, channels) = {
                let output = self.shared.output.lock().unwrap();
                (output.rate, output.channels)
            };
            let mut data = vec![0.0; rate as usize / 100 * channels];
            let most = samples_in(BUFFER_AHEAD_SECS, rate, channels)
                + most_out(rate as usize / 2, self.engine.speed, rate) * channels;
            for _ in 0..1_000_000 {
                if stop(&self.engine, self.heard.len()) {
                    return;
                }
                self.engine.poll_next();
                self.engine.poll_beats();
                self.engine.check_advanced();
                self.engine.keep_loop();
                self.engine.try_switch();
                self.engine.spill();
                if self.engine.wants_samples() {
                    self.engine.decode_some();
                    continue;
                }
                self.engine.check_finished();
                let queued = self.shared.output.lock().unwrap().samples.len();
                assert!(queued <= most, "device queue grew to {queued}");
                let n = queued.min(data.len());
                if n < data.len() {
                    let done = self.engine.track.as_ref().is_none_or(|t| t.finished);
                    assert!(done && self.engine.held.is_empty(), "starved");
                }
                if n == 0 && self.engine.track.is_none() {
                    return;
                }
                fill(&self.shared, &mut data, rate);
                self.heard.extend(&data[..n]);
            }
            panic!("never finished");
        }

        fn events(&self) -> Vec<String> {
            self.events.lock().unwrap().clone()
        }
    }

    fn plays_through(name: &str, transition: Transition, second_secs: f64, fade: usize) {
        let (a, first) = track(&format!("{name}-a"), 1, 30.0);
        let (b, second) = track(&format!("{name}-b"), 2, second_secs);
        let mut run = Run::new(&a);
        run.queue(&b, transition, Some(6.0));
        run.play(|_, _| false);
        let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
        let start = first.len() - fade;
        assert_eq!(run.heard.len(), start + second.len());
        assert!(
            run.heard[..start] == first[..start],
            "first whole up to fade"
        );
        let gain = run
            .shared
            .correction(crate::audio::loudness_gain(Some(6.0)));
        let rest = run.heard[first.len()..].iter().zip(&second[fade..]);
        assert!(
            rest.into_iter()
                .all(|(heard, s)| (heard - s * gain).abs() < 1e-6),
            "second whole at its loudness"
        );
        assert_eq!(run.events(), ["Started", "Advanced", "Ended"]);
    }

    #[test]
    fn runs_gapless_straight_on() {
        plays_through("gapless", Transition::Gapless, 15.0, 0);
    }

    #[test]
    fn crossfades_over_the_length_set() {
        plays_through(
            "crossfade",
            Transition::Crossfade(1.0, FadeCurve::EqualPower),
            15.0,
            8_000,
        );
    }

    #[test]
    fn automixes_hard_ends_over_the_shortest_blend() {
        plays_through("automix", Transition::Automix, 15.0, 3 * 8_000);
    }

    #[test]
    fn automixes_into_a_track_shorter_than_its_intro() {
        plays_through("automix-short", Transition::Automix, 4.0, 2 * 8_000);
    }

    #[test]
    fn plays_the_hold_on_while_the_next_track_opens() {
        let (a, first) = track("opening-a", 5, 10.0);
        let (b, _) = track("opening-b", 6, 15.0);
        let mut run = Run::new(&a);
        run.start_opening(&b, Transition::Automix, None);
        run.play(|_, heard| heard >= 4 * 8_000);
        assert!(run.heard[..] == first[..run.heard.len()]);
        run.open();
        run.play(|_, _| false);
        let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
        assert_eq!(run.events(), ["Started", "Advanced", "Ended"]);
    }

    fn undoes(name: &str, transition: Transition, late: bool) {
        let (a, first) = track(&format!("{name}-a"), 3, 30.0);
        let (b, _) = track(&format!("{name}-b"), 4, 15.0);
        let mut run = Run::new(&a);
        run.queue(&b, transition, None);
        run.play(|engine, _| engine.previous.is_some());
        let switched = run.heard.len();
        run.play(|engine, heard| {
            if !late {
                return heard >= switched + 8_000;
            }
            let o = engine.shared.output.lock().unwrap();
            o.switch_at
                .is_some_and(|at| o.frames_played + o.samples.len() as u64 > at + 800)
        });
        assert!(run.engine.undo_switch(), "{name}: undone");
        run.play(|_, _| false);
        let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
        assert!(run.heard == first, "{name}: first track verbatim");
        assert_eq!(run.events(), ["Started", "Ended"], "{name}");
    }

    #[test]
    fn undoing_a_crossfade_plays_the_first_track_out() {
        undoes(
            "undo-crossfade",
            Transition::Crossfade(1.0, FadeCurve::EqualPower),
            false,
        );
    }

    #[test]
    fn undoing_an_automix_switch_plays_the_first_track_out() {
        undoes("undo-automix", Transition::Automix, false);
    }

    #[test]
    fn undoing_a_switch_already_queued_drops_the_blend() {
        undoes("undo-late", Transition::Automix, true);
    }

    #[test]
    fn blends_two_decks_on_one_clock_and_hands_back_dry() {
        let rate = 16_000u32;
        let (a, first) = clicks_at("decks-a", 120.0, 42.0, rate);
        let (b, second) = clicks_at("decks-b", 126.0, 35.0, rate);
        let mut run = Run::new(&a);
        run.queue(&b, Transition::Automix, None);
        run.play(|engine, _| engine.previous.is_some());
        let (switch_at, next_warp) = {
            let o = run.shared.output.lock().unwrap();
            (
                o.switch_at.unwrap() as usize,
                o.next_warp.clone().expect("stretched"),
            )
        };
        let blend = run.engine.blend as usize;
        assert!(blend > 0);
        run.play(|_, _| false);
        let pos = run.shared.output.lock().unwrap().position();
        let _ = (std::fs::remove_file(a), std::fs::remove_file(b));

        // First track verbatim up to the blend start.
        assert_eq!(run.heard[..switch_at * 2], first[..switch_at * 2]);
        // Second track verbatim after the blend finishes (from its handed-back song frame).
        let back = Stretch::nearest(next_warp.curve.song_frames(blend as f64)) as usize;
        let after = (switch_at + blend) * 2;
        assert_eq!(run.heard[after..], second[back * 2..]);
        assert!((pos - 35.0).abs() < 0.02, "ended at {pos} s");
        assert_eq!(run.events(), ["Started", "Advanced", "Ended"]);
    }

    #[test]
    fn undoing_stretched_automix_restores_first_track_verbatim() {
        let rate = 16_000u32;
        for late in [false, true] {
            let (a, first) = clicks_at(&format!("undo-stretch-{late}-a"), 120.0, 42.0, rate);
            let (b, _) = clicks_at(&format!("undo-stretch-{late}-b"), 126.0, 35.0, rate);
            let mut run = Run::new(&a);
            run.queue(&b, Transition::Automix, None);
            run.play(|engine, _| engine.previous.is_some());
            assert!(run.shared.output.lock().unwrap().next_warp.is_some());
            if late {
                run.play(|engine, _| {
                    let o = engine.shared.output.lock().unwrap();
                    o.switch_at
                        .is_some_and(|at| o.frames_played + (o.samples.len() / 2) as u64 > at + 400)
                });
            }
            assert!(run.engine.undo_switch());
            assert!(run.shared.output.lock().unwrap().next_warp.is_none());
            run.play(|_, _| false);
            let pos = run.shared.output.lock().unwrap().position();
            let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
            assert_eq!(run.heard, first, "late={late}: first track bit-for-bit");
            assert!((pos - 42.0).abs() < 1e-3);
            assert_eq!(run.events(), ["Started", "Ended"]);
        }
    }

    struct SilentTracker;
    impl BeatTracking for SilentTracker {
        fn seed(&self, _mel: &[f32], cancel: &AtomicBool) -> Result<Option<Seed>, String> {
            while !cancel.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(2));
            }
            Ok(None)
        }
    }

    struct BeatlessTracker;
    impl BeatTracking for BeatlessTracker {
        fn seed(&self, _mel: &[f32], _cancel: &AtomicBool) -> Result<Option<Seed>, String> {
            Ok(None)
        }
    }

    struct LateTracker {
        released: AtomicBool,
        hears: bool,
    }
    impl BeatTracking for LateTracker {
        fn seed(&self, mel: &[f32], cancel: &AtomicBool) -> Result<Option<Seed>, String> {
            while !self.released.load(Ordering::Relaxed) {
                if cancel.load(Ordering::Relaxed) {
                    return Ok(None);
                }
                thread::sleep(Duration::from_millis(1));
            }
            if !self.hears {
                return Ok(None);
            }
            let bands = BeatMel::BANDS;
            let loudness: Vec<f32> = mel
                .chunks_exact(bands)
                .map(|frame| frame.iter().sum())
                .collect();
            let mean = loudness.iter().sum::<f32>() / loudness.len() as f32;
            let logits: Vec<f32> = loudness.into_iter().map(|v| v - mean).collect();
            let empty = vec![-1.0f32; logits.len()];
            Ok(automix::seed(&logits, &empty).map(|s| Seed {
                times: s.times.into_iter().map(|t| t + 0.1).collect(),
                downbeats: Vec::new(),
                gap: s.gap,
            }))
        }
    }

    #[test]
    fn beat_model_fallback_cache_and_late_replan_work() {
        let rate = 16_000u32;
        let (a, _) = clicks_at("bm-a", 120.0, 42.0, rate);
        let (b, second) = clicks_at("bm-b", 126.0, 35.0, rate);
        let key_a = AutomixKey {
            key: "a-251".into(),
            bytes: 1_000,
        };
        let key_b = AutomixKey {
            key: "b-251".into(),
            bytes: 1_000,
        };

        // 1. In-time Beatless answer is cached as modelled.
        let store = Arc::new(Mutex::new(AutomixMemory::default()));
        let mut run = Run::new_cached(&a, Some(key_a.clone()));
        run.engine.beat_tracker = Some(Arc::new(BeatlessTracker));
        run.engine.automix_store = Some(store.clone());
        run.queue_cached(&b, Transition::Automix, None, Some(key_b.clone()));
        run.play(|engine, _| engine.previous.is_some());
        for _ in 0..500 {
            run.engine.poll_beats();
            if !run.engine.beats_pending() {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert!(!run.engine.beats_pending());
        let cached_a = store.lock().unwrap().analyses("a-251", 1_000).unwrap();
        let cached_b = store.lock().unwrap().analyses("b-251", 1_000).unwrap();
        assert!(cached_a.fresh(true).unwrap().tail.is_some());
        assert!(cached_b.fresh(true).unwrap().intro.is_some());

        // 2. Silent tracker falls back to onsets alone cleanly and cancels on drop.
        let mut run_alone = Run::new(&a);
        run_alone.queue(&b, Transition::Automix, None);
        run_alone.play(|engine, _| engine.previous.is_some());
        let alone_blend = run_alone.engine.blend;
        run_alone.play(|_, _| false);

        let mut run_silent = Run::new(&a);
        run_silent.engine.beat_tracker = Some(Arc::new(SilentTracker));
        run_silent.queue(&b, Transition::Automix, None);
        run_silent.play(|engine, _| engine.previous.is_some());
        assert_eq!(run_silent.engine.blend, alone_blend);
        assert!(run_silent.engine.beats_pending());
        drop(run_silent);

        // 3. Late tracker releasing before the blend triggers re-plan onto shifted beats.
        let late = Arc::new(LateTracker {
            released: AtomicBool::new(false),
            hears: true,
        });
        let store2 = Arc::new(Mutex::new(AutomixMemory::default()));
        let mut run_late = Run::new_cached(&a, Some(key_a.clone()));
        run_late.engine.beat_tracker = Some(late.clone());
        run_late.engine.automix_store = Some(store2.clone());
        run_late.queue_cached(&b, Transition::Automix, None, Some(key_b.clone()));
        run_late.play(|engine, _| engine.previous.is_some());
        let before_switch = run_late.shared.output.lock().unwrap().switch_at.unwrap();
        late.released.store(true, Ordering::Relaxed);
        // Wait for late workers to answer and replan while still before the blend.
        for _ in 0..500 {
            run_late.engine.poll_beats();
            if !run_late.engine.beats_pending() {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert!(!run_late.engine.beats_pending());
        let after_switch = run_late.shared.output.lock().unwrap().switch_at.unwrap();
        assert_ne!(
            after_switch, before_switch,
            "replanned on late beat-model grid"
        );
        assert!(
            store2
                .lock()
                .unwrap()
                .analyses("a-251", 1_000)
                .unwrap()
                .fresh(true)
                .unwrap()
                .tail
                .is_some()
        );
        let warp = run_late
            .shared
            .output
            .lock()
            .unwrap()
            .next_warp
            .clone()
            .unwrap();
        let blend = run_late.engine.blend as usize;
        run_late.play(|_, _| false);
        let back = Stretch::nearest(warp.curve.song_frames(blend as f64)) as usize;
        let after = (after_switch as usize + blend) * 2;
        assert_eq!(run_late.heard[after..], second[back * 2..]);

        // 4. Late beatless answer keeps the onsets plan unchanged while still caching modelled.
        let late_none = Arc::new(LateTracker {
            released: AtomicBool::new(false),
            hears: false,
        });
        let store3 = Arc::new(Mutex::new(AutomixMemory::default()));
        let mut run_none = Run::new_cached(&a, Some(key_a.clone()));
        run_none.engine.beat_tracker = Some(late_none.clone());
        run_none.engine.automix_store = Some(store3.clone());
        run_none.queue_cached(&b, Transition::Automix, None, Some(key_b.clone()));
        run_none.play(|engine, _| engine.previous.is_some());
        let before_none = run_none.shared.output.lock().unwrap().switch_at.unwrap();
        late_none.released.store(true, Ordering::Relaxed);
        for _ in 0..500 {
            run_none.engine.poll_beats();
            if !run_none.engine.beats_pending() {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert!(!run_none.engine.beats_pending());
        assert_eq!(
            run_none.shared.output.lock().unwrap().switch_at.unwrap(),
            before_none
        );
        assert!(
            store3
                .lock()
                .unwrap()
                .analyses("a-251", 1_000)
                .unwrap()
                .fresh(true)
                .unwrap()
                .tail
                .is_some()
        );

        // 5. Late answer arriving after the blend has already started leaves it alone.
        let late_mid = Arc::new(LateTracker {
            released: AtomicBool::new(false),
            hears: true,
        });
        let store4 = Arc::new(Mutex::new(AutomixMemory::default()));
        let mut run_mid = Run::new_cached(&a, Some(key_a));
        run_mid.engine.beat_tracker = Some(late_mid.clone());
        run_mid.engine.automix_store = Some(store4.clone());
        run_mid.queue_cached(&b, Transition::Automix, None, Some(key_b));
        run_mid.play(|engine, _| engine.shared.output.lock().unwrap().advanced);
        late_mid.released.store(true, Ordering::Relaxed);
        for _ in 0..500 {
            run_mid.engine.poll_beats();
            if !run_mid.engine.beats_pending() {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert!(!run_mid.engine.beats_pending());
        assert!(
            store4
                .lock()
                .unwrap()
                .analyses("a-251", 1_000)
                .unwrap()
                .fresh(true)
                .unwrap()
                .tail
                .is_some()
        );
        run_mid.play(|_, _| false);
        assert_eq!(
            run_mid.heard, run_alone.heard,
            "mid-blend answer leaves audio untouched"
        );
        assert_eq!(run_mid.events(), ["Started", "Advanced", "Ended"]);

        let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
    }

    fn skips(name: &str, played: usize) {
        let (a, first) = track(&format!("{name}-a"), 7, 10.0);
        let (b, second) = track(&format!("{name}-b"), 8, 5.0);
        let mut run = Run::new(&a);
        run.play(|_, heard| heard >= 8_000);
        let skipped = run.heard.len();
        run.engine.fade_out();
        assert!(matches!(run.engine.skip, Some(Skip::Fading)));
        run.play(|_, heard| heard >= skipped + played);
        let position = || run.shared.output.lock().unwrap().position();
        assert_eq!(position(), played as f64 / 8_000.0);
        let download = Download::open(b.clone());
        let decoder = Decoder::open(download.reader(), "").unwrap();
        let loudness = crate::audio::loudness_gain(Some(6.0));
        run.engine.begin(
            decoder,
            download,
            &test_opening(0, false, Some(6.0), 0.0),
            0.0,
            None,
        );
        run.play(|_, _| false);
        let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
        let position = run.shared.output.lock().unwrap().position();
        assert_eq!(position, second.len() as f64 / 8_000.0);

        let fade = samples_in(SKIP_FADE_SECS, 8_000, 1);
        let rest = fade - played;
        let gain = run.shared.correction(loudness);
        let out = |j: usize| first[skipped + j] * equal_power(j as f32 / fade as f32).1;
        let mut expected = first[..skipped].to_vec();
        expected.extend((0..played).map(out));
        expected.extend((0..rest).map(|t| {
            let (fade_in, fade_out) = equal_power(t as f32 * (1.0 / rest as f32));
            gain * second[t] * fade_in + out(played + t) * fade_out
        }));
        expected.extend(second[rest..].iter().map(|s| gain * s));
        assert_eq!(run.heard.len(), expected.len());
        let worst = (run.heard.iter().zip(&expected)).fold(0f32, |m, (h, e)| m.max((h - e).abs()));
        assert!(worst < 1e-5, "{name}: off by {worst}");
        assert_eq!(run.events(), ["Started", "Started", "Ended"]);
    }

    #[test]
    fn a_skip_fades_into_the_track_chosen() {
        skips("skip-at-once", 0);
        skips("skip-later", 800);
    }

    fn position(run: &Run) -> f64 {
        run.shared.output.lock().unwrap().position()
    }

    const NEAR_SECS: f64 = 0.06;

    /// `heard` is `song` up to frame `end`, then laps of `start..end`.
    fn loops_like(heard: &[f32], song: &[f32], start: usize, end: usize) {
        assert!(heard[..end] == song[..end], "plays up to the end");
        for lap in heard[end..].chunks(end - start) {
            lap_like(lap, song, start, end);
        }
    }

    /// A lap of `start..end`, with what followed `end` fading out under its start.
    fn lap_like(lap: &[f32], song: &[f32], start: usize, end: usize) {
        let fade = samples_in(SEEK_FADE_SECS, 8_000, 1) as f32;
        for (i, &heard) in lap.iter().enumerate() {
            // Past the fade, exactly the song.
            let (rise, fall) = equal_power(i as f32 / fade);
            let past = song.get(end + i).copied().unwrap_or(0.0);
            assert!(heard == song[start + i] * rise + past * fall, "sample {i}");
        }
    }

    #[test]
    fn loops_sample_exact_until_cleared() {
        let (a, first) = track("loop", 41, 12.0);
        let mut run = Run::new(&a);
        run.engine.set_loop(Some((2.0, 6.0)));
        // Just past a jump, before the next is queued.
        run.play(|_, heard| heard >= 81_600);
        loops_like(&run.heard, &first, 16_000, 48_000);
        assert!((position(&run) - 2.2).abs() < 1e-9);
        run.engine.set_loop(None);
        run.play(|_, _| false);
        let _ = std::fs::remove_file(a);
        assert!(run.heard[81_600..] == first[17_600..]);
        assert_eq!(run.events(), ["Started", "Ended"]);
    }

    #[test]
    fn changing_a_loop_with_its_jump_queued_stays_sample_exact() {
        let (a, first) = track("loop-queued", 46, 12.0);
        // Cleared, then moved to 3..5.5 s, at 5 s with the jump back to 2 s queued.
        for span in [None, Some((3.0, 5.5))] {
            let mut run = Run::new(&a);
            run.engine.set_loop(Some((2.0, 6.0)));
            run.play(|_, heard| heard >= 72_000);
            assert!(run.shared.output.lock().unwrap().loop_back.is_some());
            run.engine.set_loop(span);
            run.play(|_, heard| heard >= 100_000);
            assert!(run.heard[72_000..76_000] == first[40_000..44_000]);
            if span.is_some() {
                lap_like(&run.heard[76_000..96_000], &first, 24_000, 44_000);
                lap_like(&run.heard[96_000..100_000], &first, 24_000, 44_000);
            } else {
                assert!(run.heard[76_000..100_000] == first[44_000..68_000]);
            }
        }
        let _ = std::fs::remove_file(a);
    }

    #[test]
    fn a_loop_holds_off_the_next_track() {
        for transition in [
            Transition::Gapless,
            Transition::Crossfade(1.0, FadeCurve::EqualPower),
        ] {
            let (a, first) = track("loop-next-a", 42, 10.0);
            let (b, _) = track("loop-next-b", 43, 5.0);
            let mut run = Run::new(&a);
            run.queue(&b, transition, None);
            // Ends with the song, so it would otherwise move on there.
            run.engine.set_loop(Some((7.0, 10.0)));
            run.play(|_, heard| heard >= 150_000);
            loops_like(&run.heard, &first, 56_000, 80_000);
            assert!(run.engine.next.is_some());
            assert_eq!(run.events(), ["Started"]);
            run.engine.set_loop(None);
            run.play(|_, _| false);
            let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
            assert_eq!(run.events(), ["Started", "Advanced", "Ended"]);
        }
    }

    #[test]
    fn a_loop_set_behind_whats_queued_cuts_it_there() {
        let (a, first) = track("loop-behind", 44, 8.0);
        let mut run = Run::new(&a);
        run.play(|_, heard| heard >= 40_000);
        // The queue already runs past the end.
        run.engine.set_loop(Some((1.0, 5.5)));
        run.play(|_, heard| heard >= 60_000);
        assert!(run.heard[40_000..44_000] == first[40_000..44_000]);
        lap_like(&run.heard[44_000..60_000], &first, 8_000, 44_000);
        // Past the end altogether, it jumps back at once, past a fade-in should it re-seek.
        run.engine.set_loop(Some((1.0, 2.5)));
        run.play(|_, heard| heard >= 64_000);
        assert!(run.heard[60_080..64_000] == first[8_080..12_000]);
        run.engine.clear();
        let _ = std::fs::remove_file(a);
        assert_eq!(run.engine.ab_loop, None);
    }

    #[test]
    fn loops_in_song_time_at_a_speed() {
        let (a, _) = track("loop-speed", 45, 8.0);
        let mut run = Run::new(&a);
        run.engine.set_speed(2.0);
        run.engine.set_loop(Some((2.0, 4.0)));
        run.play(|engine, heard| {
            let at = engine.shared.output.lock().unwrap().position();
            assert!(at < 4.0 + 1e-6, "{at} past the end");
            heard >= 40_000
        });
        let _ = std::fs::remove_file(a);
        assert!((2.0..4.0).contains(&position(&run)));
        assert_eq!(run.events(), ["Started"]);
    }

    #[test]
    fn plays_at_a_speed_keeping_the_pitch_and_song_time() {
        let step = std::f64::consts::TAU * 440.0 / 8_000.0;
        let sine: Vec<f32> = (0..48_000)
            .map(|i| (0.5 * (i as f64 * step).sin()) as f32)
            .collect();
        let (a, _) = written("speed-sine", &sine, 1);
        let mut run = Run::new(&a);
        run.engine.set_speed(1.25);
        run.play(|_, heard| heard >= 16_000);
        assert!((position(&run) - 2.5).abs() < NEAR_SECS);
        run.play(|_, _| false);
        let _ = std::fs::remove_file(a);
        assert!(run.heard.len().abs_diff(38_400) < 1_200);
        let crossings = run.heard[12_000..20_000]
            .windows(2)
            .filter(|w| (w[0] < 0.0) != (w[1] < 0.0))
            .count();
        assert!(crossings.abs_diff(880) < 10);
        assert!((position(&run) - 6.0).abs() < NEAR_SECS);
        assert_eq!(run.events(), ["Started", "Ended"]);
    }

    #[test]
    fn a_loop_jump_fades_across_rather_than_clicking() {
        let step = std::f64::consts::TAU * 110.0 / 8_000.0;
        let sine: Vec<f32> = (0..40_000)
            .map(|i| (0.5 * (i as f64 * step).sin()) as f32)
            .collect();
        let (a, _) = written("loop-declick", &sine, 1);
        let mut run = Run::new(&a);
        // Mid-wave at the end and not at the start, so a hard jump steps about 0.45.
        run.engine.set_loop(Some((1.0, 2.53)));
        run.play(|_, heard| heard >= 40_000);
        let _ = std::fs::remove_file(a);
        let worst = (run.heard.windows(2)).fold(0f32, |m, w| m.max((w[1] - w[0]).abs()));
        assert!(worst < 0.1, "jumped by {worst}");
        // Two laps of 12_240 frames after the first 20_240.
        assert!((position(&run) - (1.0 + 7_520.0 / 8_000.0)).abs() < NEAR_SECS);
    }

    #[test]
    fn a_seek_fades_across_rather_than_clicking() {
        let step = std::f64::consts::TAU * 110.0 / 8_000.0;
        let sine: Vec<f32> = (0..40_000)
            .map(|i| (0.5 * (i as f64 * step).sin()) as f32)
            .collect();
        let (a, _) = written("seek-declick", &sine, 1);
        // The device may eat most of the 80-frame tail before the new audio comes.
        for eaten in [0, 76] {
            let mut run = Run::new(&a);
            run.play(|_, heard| heard >= 8_080);
            run.engine.seek(3.0);
            let from = position(&run);
            // A coarse seek lands on the packet before.
            assert!((2.5..=3.0).contains(&from), "at {from}");
            let mut early = vec![0.0; eaten];
            fill(&run.shared, &mut early, 8_000);
            run.heard.extend(&early);
            run.play(|_, heard| heard >= 16_000);
            // This sine moves at most 0.04 a sample; a hard cut here jumps about 0.3.
            let worst = (run.heard.windows(2)).fold(0f32, |m, w| m.max((w[1] - w[0]).abs()));
            assert!(worst < 0.1, "jumped by {worst} with {eaten} eaten");
            // Time restarts as the new audio lands, after whatever was eaten.
            assert!((position(&run) - (from + 7_920.0 / 8_000.0)).abs() < NEAR_SECS);
        }
        let _ = std::fs::remove_file(a);
    }

    #[test]
    fn moves_on_and_seeks_in_song_time_at_a_speed() {
        for transition in [
            Transition::Gapless,
            Transition::Crossfade(1.0, FadeCurve::EqualPower),
        ] {
            let (a, _) = track("speed-a", 9, 10.0);
            let (b, _) = track("speed-b", 10, 5.0);
            let mut run = Run::new(&a);
            run.engine.set_speed(0.8);
            run.engine.seek(4.0);
            let from = position(&run);
            run.play(|_, heard| heard >= 8_000);
            assert!(((position(&run) - from) - 0.8).abs() < NEAR_SECS);
            run.queue(&b, transition, None);
            run.play(|_, _| false);
            let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
            let fade = if transition == Transition::Gapless {
                0.0
            } else {
                1.0
            };
            let secs = (15.0 - from - fade) / 0.8 - run.heard.len() as f64 / 8_000.0;
            assert!(secs.abs() < 0.15);
            assert!((position(&run) - 5.0).abs() < NEAR_SECS);
            assert_eq!(run.events(), ["Started", "Advanced", "Ended"]);
        }
    }

    #[test]
    fn automixes_on_the_beat_at_a_speed() {
        let rate = 16_000u32;
        let mut at_one = None;
        for speed in [1.0, 0.5, 0.8, 1.3, 2.0] {
            let (a, _) = clicks_at(&format!("speed-mix-{speed}-a"), 120.0, 42.0, rate);
            let (b, _) = clicks_at(&format!("speed-mix-{speed}-b"), 126.0, 35.0, rate);
            let mut run = Run::new(&a);
            run.engine.set_speed(speed);
            run.queue(&b, Transition::Automix, None);
            run.play(|engine, _| engine.previous.is_some());
            let warp = run.shared.output.lock().unwrap().next_warp.clone();
            let blend = run.engine.blend as f64 * speed / f64::from(rate);
            run.play(|_, _| false);
            let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
            assert!(warp.is_some(), "{speed}: tempi matched on dual decks");
            let at_one = *at_one.get_or_insert(blend);
            assert!(
                (blend - at_one).abs() < 0.15,
                "{speed}: {blend} vs {at_one}"
            );
            assert!(
                (position(&run) - 35.0).abs() < 0.15,
                "{speed}: {}",
                position(&run)
            );
            assert_eq!(run.events(), ["Started", "Advanced", "Ended"], "{speed}");
        }
    }

    #[test]
    fn a_new_speed_carries_on_from_where_it_is_heard() {
        let (a, _) = track("speed-change-a", 11, 10.0);
        let (b, _) = track("speed-change-b", 12, 5.0);
        let mut run = Run::new(&a);
        run.queue(&b, Transition::Crossfade(1.0, FadeCurve::EqualPower), None);
        run.play(|_, heard| heard >= 16_000);
        let at = position(&run);
        run.engine.set_speed(1.5);
        let from = position(&run);
        assert!(from <= at && at - from < 0.15);
        assert!(run.engine.next.is_none());
        run.play(|_, heard| heard >= 24_000);
        assert!(((position(&run) - from) - 1.5).abs() < NEAR_SECS);
        run.play(|_, _| false);
        let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
        assert!((position(&run) - 10.0).abs() < NEAR_SECS);
        assert_eq!(run.events(), ["Started", "NextDropped", "Ended"]);
    }

    #[test]
    fn a_new_speed_waits_for_a_blend_heard() {
        for transition in [
            Transition::Crossfade(1.0, FadeCurve::EqualPower),
            Transition::Automix,
        ] {
            let (a, _) = track("speed-heard-a", 13, 10.0);
            let (b, _) = track("speed-heard-b", 14, 5.0);
            let mut plain = Run::new(&a);
            plain.queue(&b, transition, None);
            plain.play(|_, _| false);
            let mut run = Run::new(&a);
            run.queue(&b, transition, None);
            run.play(|engine, _| engine.shared.output.lock().unwrap().advanced);
            let played = run.shared.output.lock().unwrap().frames_played;
            let blend = run.engine.blend;
            let blended = run.heard.len() + (blend - played) as usize;
            run.engine.set_speed(1.5);
            run.play(|_, _| false);
            let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
            assert!(run.heard[..blended] == plain.heard[..blended]);
            let rest = (run.heard.len() - blended) as f64 / 8_000.0;
            let want = (5.0 - blend as f64 / 8_000.0) / 1.5;
            assert!((rest - want).abs() < 0.15);
            assert!((position(&run) - 5.0).abs() < NEAR_SECS);
            assert_eq!(run.events(), ["Started", "Advanced", "Ended"]);
        }
    }

    #[test]
    fn a_skip_fades_into_a_track_at_a_new_speed() {
        for before in [true, false] {
            let (a, first) = track("speed-skip-a", 15, 10.0);
            let (b, _) = track("speed-skip-b", 16, 5.0);
            let mut run = Run::new(&a);
            run.play(|_, heard| heard >= 8_000);
            run.engine.fade_out();
            if before {
                run.engine.set_speed(1.25);
            }
            let download = Download::open(b.clone());
            let mut decoder = Decoder::open(download.reader(), "").unwrap();
            let start = decoder.seek(2.0).unwrap();
            run.engine.begin(
                decoder,
                download,
                &test_opening(0, false, None, 2.0),
                start,
                None,
            );
            if !before {
                run.engine.set_speed(1.25);
            }
            let kept = matches!(run.engine.skip, Some(Skip::Into(at, _)) if at == start);
            run.play(|_, _| false);
            let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
            assert!(kept);
            assert_eq!(run.heard[..8_000], first[..8_000]);
            assert!((position(&run) - 5.0).abs() < NEAR_SECS);
            let secs = run.heard.len() as f64 / 8_000.0 - 1.0;
            assert!(((5.0 - start) / 1.25 - secs).abs() < 0.1);
            assert_eq!(run.events(), ["Started", "Started", "Ended"]);
        }
    }

    #[test]
    fn a_new_speed_after_the_end_plays_nothing_again() {
        let (a, _) = track("speed-ended", 17, 2.0);
        let mut run = Run::new(&a);
        run.play(|_, _| false);
        let heard = run.heard.len();
        run.engine.set_speed(1.5);
        run.play(|_, _| false);
        let _ = std::fs::remove_file(a);
        assert_eq!(run.heard.len(), heard);
        assert_eq!(run.events(), ["Started", "Ended"]);
    }

    /// Mixes each audio file in `LILY_MIX_DIR` (or downloads) to WAVs for listening.
    #[test]
    #[ignore = "renders real tracks, to listen to"]
    fn renders_automixes() {
        struct Print;
        impl log::Log for Print {
            fn enabled(&self, metadata: &log::Metadata) -> bool {
                metadata.target().ends_with("automix")
            }
            fn log(&self, record: &log::Record) {
                if self.enabled(record.metadata()) {
                    println!("  {}", record.args());
                }
            }
            fn flush(&self) {}
        }
        let _ = log::set_logger(&Print);
        log::set_max_level(log::LevelFilter::Debug);
        let files = super::super::automix::tests::mix_files();
        let pairs: Vec<(usize, usize)> = if files.len() == 1 {
            vec![(0, 0)]
        } else {
            (1..files.len()).map(|i| (i - 1, i)).collect()
        };
        let format = |path: &Path| {
            let decoder = Decoder::open(Download::open(path.to_owned()).reader(), "").ok()?;
            Some((decoder.rate, decoder.channels))
        };
        for (a, b) in pairs {
            println!("{} into {}", files[a].display(), files[b].display());
            let (Some(from), Some(into), Some(secs)) = (
                format(&files[a]),
                format(&files[b]),
                crate::local::tests::secs(&files[a]),
            ) else {
                println!("  skipped: won't open, or has no length");
                continue;
            };
            if from.1 != into.1 || !can_match_rate(into.0, from.0) {
                println!("  skipped: formats cannot match");
                continue;
            }
            let mut run = Run::new(&files[a]);
            run.engine.seek((f64::from(secs) - 40.0).max(0.0));
            run.queue(&files[b], Transition::Automix, None);
            let (rate, channels) = {
                let output = run.shared.output.lock().unwrap();
                (output.rate, output.channels)
            };
            let wanted = samples_in(60.0, rate, channels);
            run.play(|_, heard| heard >= wanted);
            let path = std::env::temp_dir().join(format!("lily-automix-{a}-{b}.wav"));
            crate::local::tests::write_wav(&path, &run.heard, rate, channels as u16);
            println!("  wrote {}", path.display());
        }
    }

    fn fade(tail: Vec<f32>, old_gain: f32) -> Fade {
        let frames = tail.len() / 2;
        Fade {
            mixer: Mixer::new(frames, Style::CROSSFADE, 48_000, 2),
            original: FadeOrigin::Float(tail.into()),
            original_pos: 0,
            outgoing_deck: None,
            total_frames: frames,
            mixed_frames: 0,
            channels: 2,
            old_gain,
            old_buf: Vec::new(),
            feed_buf: Vec::new(),
        }
    }

    #[test]
    fn fades_with_equal_power_and_across_packets() {
        let mut f = fade(vec![1.0; 2_000], 1.0);
        let mut samples = vec![1.0; 2_000];
        f.mix(&mut samples);
        assert!(f.done());
        assert_eq!(samples[..2], [1.0, 1.0]);
        let (fade_in, fade_out) = (500.0 / 1_000.0 * FRAC_PI_2).sin_cos();
        assert!((samples[500 * 2] - (fade_in + fade_out)).abs() < 1e-6);

        let tail: Vec<f32> = (0..960).map(|i| (i as f32 * 0.01).sin()).collect();
        let new: Vec<f32> = (0..960).map(|i| (i as f32 * 0.03).cos()).collect();
        let mut whole = new.clone();
        fade(tail.clone(), 0.5).mix(&mut whole);
        let mut split = fade(tail, 0.5);
        let mut parts = new;
        for part in parts.chunks_mut(122) {
            split.mix(part);
        }
        assert_eq!(parts, whole);

        let mut short = fade(vec![0.5; 4], 2.0);
        let mut s = vec![0.25; 10];
        short.mix(&mut s);
        assert!(short.done() && s[0] == 1.0 && s[4..] == [0.25; 6]);
    }

    #[test]
    fn trims_silence_and_spills_within_bounds() {
        let mut held = HeldPcm::new();
        let input: Vec<f32> = [0.25; 4]
            .into_iter()
            .chain([0.5; 4])
            .chain([0.0; 6])
            .collect();
        held.extend_from_f32(&input);
        trim_silence(&mut held, 2, 20);
        let mut out = VecDeque::new();
        held.drain_into_deque(held.len(), &mut out);
        assert_eq!(out, [0.25, 0.25, 0.25, 0.25, 0.5, 0.5, 0.5, 0.5]);

        let mut capped = HeldPcm::new();
        let capped_input: Vec<f32> = [0.5; 4].into_iter().chain([0.0; 8]).collect();
        capped.extend_from_f32(&capped_input);
        trim_silence(&mut capped, 2, 2);
        assert_eq!(capped.len(), 10);

        let (low, ahead) = (100, 200);
        assert_eq!(to_spill(1_000, 0, 0, low, ahead), ahead);
        assert_eq!(to_spill(1_000, 0, 150, low, ahead), 50);
        assert_eq!(to_spill(50, 0, 0, low, ahead), 50);
        assert_eq!(to_spill(900, 800, 150, low, ahead), 50);
        assert_eq!(to_spill(800, 800, 40, low, ahead), 60);
        assert_eq!(to_spill(300, 800, 0, low, ahead), 0);
        assert!(is_silent(&[0.0, -0.000_5]) && !is_silent(&[0.0, 0.01]));
    }

    fn run_loaded(first: &Path, start_at: f64, skip_silence: bool) -> Run {
        let download = Download::open(first.to_owned());
        let mut decoder = Decoder::open(download.reader(), "").unwrap();
        let (rate, channels) = (decoder.rate, decoder.channels);
        let shared = Arc::new(Shared::default());
        {
            let mut output = shared.output.lock().unwrap();
            (output.rate, output.channels, output.gain) = (rate, channels, 1.0);
        }
        let events = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&events);
        let on_event = move |e: PlayerEvent| log.lock().unwrap().push(format!("{e:?}"));
        let (_, rx) = mpsc::channel();
        let mut engine = Engine::new(rx, Arc::clone(&shared), Box::new(on_event));
        engine.skip_silence = skip_silence;
        *shared.download.lock().unwrap() = Some(Arc::clone(&download));
        let start = if start_at > 0.0 {
            decoder.seek(start_at).unwrap()
        } else {
            0.0
        };
        engine.begin(
            decoder,
            download,
            &test_opening(0, false, None, start_at),
            start,
            None,
        );
        shared.output.lock().unwrap().gain = 1.0;
        Run {
            engine,
            shared,
            events,
            heard: Vec::new(),
        }
    }

    fn sounding_range(samples: &[f32]) -> std::ops::Range<usize> {
        let first = samples.iter().position(|s| s.abs() >= SILENCE).unwrap_or(0);
        let last = samples
            .iter()
            .rposition(|s| s.abs() >= SILENCE)
            .map_or(0, |i| i + 1);
        first..last
    }

    #[test]
    fn skip_silence_trims_both_edges_gaplessly_keeping_mid_song_gap() {
        let mut noise = super::super::automix::tests::white(21);
        let mut tone = |secs: f64| -> Vec<f32> {
            (0..(secs * 8_000.0) as usize)
                .map(|_| noise() * 0.5 + 0.25)
                .collect()
        };
        let mut one_samples = vec![0.0; 8_000];
        one_samples.extend(tone(3.0));
        one_samples.extend(vec![0.0; 12_000]);
        one_samples.extend(tone(3.0));
        one_samples.extend(vec![0.0; 12_000]);

        let mut two_samples = vec![0.0; 6_000];
        two_samples.extend(tone(3.0));
        two_samples.extend(vec![0.0; 6_000]);

        let (a, decoded_one) = written("skip-sil-a", &one_samples, 1);
        let (b, decoded_two) = written("skip-sil-b", &two_samples, 1);
        let first = sounding_range(&decoded_one);
        let second = sounding_range(&decoded_two);

        let mut run = run_loaded(&a, 0.0, true);
        run.queue(&b, Transition::Gapless, None);
        run.play(|_, heard| heard >= 4_000);
        let pos = position(&run);
        let expected_pos = (first.start + run.heard.len()) as f64 / 8_000.0;
        assert!((pos - expected_pos).abs() < 0.02);
        run.play(|_, _| false);
        let _ = (std::fs::remove_file(a), std::fs::remove_file(b));

        let mut expected = decoded_one[first.clone()].to_vec();
        expected.extend_from_slice(&decoded_two[second.clone()]);
        assert_eq!(run.heard, expected);
        assert!((position(&run) - second.end as f64 / 8_000.0).abs() < 0.02);
        assert_eq!(run.events(), ["Started", "Advanced", "Ended"]);
    }

    #[test]
    fn skip_silence_plays_all_silent_tracks_instead_of_failing() {
        let silent = vec![0.0; 16_000];
        let (s1, decoded_silent) = written("skip-all-silent-1", &silent, 1);
        let mut run = run_loaded(&s1, 0.0, true);
        run.play(|_, _| false);
        assert_eq!(run.heard.len(), decoded_silent.len());
        assert_eq!(run.events(), ["Started", "Ended"]);

        let (a, _) = track("skip-all-silent-a", 22, 3.0);
        let mut run = run_loaded(&a, 0.0, true);
        run.queue(&s1, Transition::Gapless, None);
        run.play(|_, _| false);
        let _ = (std::fs::remove_file(a), std::fs::remove_file(s1));
        assert_eq!(run.events(), ["Started", "Advanced", "Ended"]);
    }

    #[test]
    fn skip_silence_leaves_a_track_started_part_way_alone() {
        let mut noise = super::super::automix::tests::white(23);
        let mut samples = vec![0.0; 16_000];
        samples.extend((0..24_000).map(|_| noise() * 0.5 + 0.25));
        let (a, decoded) = written("skip-partway", &samples, 1);
        let mut run = run_loaded(&a, 0.5, true);
        let started_at = position(&run);
        run.play(|_, heard| heard >= 4_000);
        let _ = std::fs::remove_file(a);
        assert!(started_at < 1.0, "started inside the leading silence");
        assert!(
            run.heard.iter().all(|s| s.abs() < SILENCE),
            "did not skip past the leading silence"
        );
        assert_eq!(run.heard.len(), 4_000);
        let offset = (started_at * 8_000.0).round() as usize;
        assert_eq!(run.heard, decoded[offset..offset + 4_000]);
    }

    #[test]
    fn skip_silence_caps_trailing_trim_at_limit() {
        let mut noise = super::super::automix::tests::white(24);
        let mut samples: Vec<f32> = (0..16_000).map(|_| noise() * 0.5 + 0.25).collect();
        samples.extend(vec![0.0; 48_000]);
        let (a, decoded) = written("skip-cap", &samples, 1);
        let mut run = run_loaded(&a, 0.0, true);
        run.play(|_, _| false);
        let _ = std::fs::remove_file(a);
        let max_cut = samples_in(SILENCE_TRIM_SECS, 8_000, 1);
        assert_eq!(run.heard.len(), decoded.len() - max_cut);
        assert_eq!(run.events(), ["Started", "Ended"]);
    }

    #[test]
    fn prepare_is_a_noop_while_a_track_is_loaded() {
        let (a, _) = track("prepare-noop", 25, 1.0);
        let mut run = Run::new(&a);
        run.engine.prepare();
        let _ = std::fs::remove_file(a);
        assert!(run.engine.stream.is_none());
        assert!(run.events().is_empty());
    }

    #[test]
    fn skip_silence_starts_and_seeks_without_starving() {
        let (a, _) = track("skip-no-starve", 26, 8.0);
        for speed in [1.0, 0.5] {
            let download = Download::open(a.clone());
            let decoder = Decoder::open(download.reader(), "").unwrap();
            let (rate, channels) = (decoder.rate, decoder.channels);
            let shared = Arc::new(Shared::default());
            {
                let mut output = shared.output.lock().unwrap();
                (output.rate, output.channels, output.gain) = (rate, channels, 1.0);
            }
            let events = Arc::new(Mutex::new(Vec::new()));
            let log = Arc::clone(&events);
            let (_, rx) = mpsc::channel();
            let mut engine = Engine::new(
                rx,
                Arc::clone(&shared),
                Box::new(move |e: PlayerEvent| log.lock().unwrap().push(format!("{e:?}"))),
            );
            engine.skip_silence = true;
            engine.speed = speed;
            *shared.download.lock().unwrap() = Some(Arc::clone(&download));
            engine.begin(
                decoder,
                download,
                &test_opening(0, false, None, 0.0),
                0.0,
                None,
            );
            for _ in 0..8 {
                engine.decode_some();
                if !shared.output.lock().unwrap().samples.is_empty() {
                    break;
                }
            }
            assert!(
                !shared.output.lock().unwrap().samples.is_empty(),
                "speed {speed}: output should be fed straight away"
            );
            assert_eq!(*events.lock().unwrap(), ["Started"], "speed {speed}");
            let mut buf = vec![0.0; rate as usize / 100 * channels];
            fill(&shared, &mut buf, rate);
            assert!(
                !shared.output.lock().unwrap().underrun,
                "speed {speed}: should not underrun on start"
            );

            engine.seek(2.0);
            for _ in 0..8 {
                engine.decode_some();
                if !shared.output.lock().unwrap().samples.is_empty() {
                    break;
                }
            }
            assert!(
                !shared.output.lock().unwrap().samples.is_empty(),
                "speed {speed}: output should be fed straight after seek"
            );
        }
        let _ = std::fs::remove_file(a);

        let (low, ahead) = (100, 200);
        assert_eq!(to_spill_feeding(50, 800, 0, low, ahead), 50);
        assert_eq!(to_spill_feeding(300, 800, 80, low, ahead), 20);
        assert_eq!(to_spill_feeding(300, 800, 100, low, ahead), 0);
        assert_eq!(to_spill_feeding(850, 800, 100, low, ahead), 50);
    }

    #[test]
    fn skip_silence_does_not_starve_after_skip_into_and_trims_trailing() {
        let mut noise = super::super::automix::tests::white(27);
        let mut tone = |secs: f64| -> Vec<f32> {
            (0..(secs * 8_000.0) as usize)
                .map(|_| noise() * 0.5 + 0.25)
                .collect()
        };
        let (a, _) = written("skip-into-a", &tone(4.0), 1);
        let mut b_samples = vec![0.0; 4_608];
        b_samples.extend(tone(4.0));
        b_samples.extend(vec![0.0; 8_000]);
        let (b, decoded_b) = written("skip-into-b", &b_samples, 1);

        let mut run = run_loaded(&a, 0.0, true);
        run.play(|_, heard| heard >= 8_000);
        run.engine.fade_out();
        assert!(matches!(run.engine.skip, Some(Skip::Fading)));

        let download = Download::open(b.clone());
        let decoder = Decoder::open(download.reader(), "").unwrap();
        run.engine.begin(
            decoder,
            download,
            &test_opening(0, false, None, 0.0),
            0.0,
            None,
        );
        assert!(run.engine.track.as_ref().unwrap().lead_trim.is_some());
        assert_eq!(run.events(), ["Started"]);

        while run.engine.skip.is_some() {
            run.engine.decode_some();
        }
        assert_eq!(run.events(), ["Started", "Started"]);
        let after_first = run.shared.output.lock().unwrap().samples.len();
        run.engine.decode_some();
        assert!(
            run.shared.output.lock().unwrap().samples.len() > after_first,
            "packet after Skip::Into must feed output immediately under skip_silence"
        );

        let mut buf = vec![0.0; 80];
        for _ in 0..100_000 {
            run.engine.spill();
            if run.engine.wants_samples() {
                run.engine.decode_some();
            }
            run.engine.check_finished();
            let queued = run.shared.output.lock().unwrap().samples.len();
            if queued == 0 && run.engine.track.is_none() {
                break;
            }
            fill(&run.shared, &mut buf, 8_000);
            if run.engine.track.as_ref().is_some_and(|t| !t.finished) {
                assert!(
                    !run.shared.output.lock().unwrap().underrun,
                    "skip_silence starved after Skip::Into"
                );
            }
        }
        let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
        assert_eq!(run.events(), ["Started", "Started", "Ended"]);
        let sounding = sounding_range(&decoded_b);
        let pos = position(&run);
        assert!(
            (pos - sounding.end as f64 / 8_000.0).abs() < 0.05,
            "trailing silence trimmed under Skip::Into: {pos} vs {}",
            sounding.end as f64 / 8_000.0
        );

        let (c, _) = track("skip-into-trim-c", 28, 2.0);
        let mut run = Run::new(&c);
        run.engine.skip = Some(Skip::Into(0.0, 1.0));
        run.shared.output.lock().unwrap().samples.clear();
        let mut pkt = vec![0.5, 0.5, 0.5, 0.5, 0.0, 0.0, 0.0, 0.0];
        run.engine.push_with_trim(&mut pkt, 2, Some(8));
        let _ = std::fs::remove_file(c);
        assert_eq!(run.shared.output.lock().unwrap().samples.len(), 4);
    }

    #[test]
    fn skip_silence_handles_exact_four_second_all_silent_and_crossfade() {
        let exact = vec![0.0; samples_in(SILENCE_TRIM_SECS, 8_000, 1)];
        let (s, decoded) = written("skip-exact-4s", &exact, 1);

        let mut run = run_loaded(&s, 0.0, true);
        run.play(|_, _| false);
        assert_eq!(run.heard.len(), decoded.len());
        assert_eq!(run.events(), ["Started", "Ended"]);

        let (a, _) = track("skip-exact-a", 29, 3.0);
        let mut run = run_loaded(&a, 0.0, true);
        run.queue(&s, Transition::Gapless, None);
        run.play(|_, _| false);
        assert_eq!(run.events(), ["Started", "Advanced", "Ended"]);

        let mut run = run_loaded(&s, 0.0, true);
        run.queue(&a, Transition::Crossfade(1.0, FadeCurve::EqualPower), None);
        run.play(|_, _| false);
        let _ = (std::fs::remove_file(s), std::fs::remove_file(a));
        assert_eq!(run.events(), ["Started", "Advanced", "Ended"]);
        assert!(
            run.heard.len() > decoded.len(),
            "all-silent track kept its audio into the crossfade"
        );
    }

    #[test]
    fn skip_silence_handles_non_seekable_all_silent_stream() {
        use std::io::{Cursor, Read, Seek, SeekFrom};
        use symphonia::core::io::MediaSource;

        struct NonSeekable(Cursor<Vec<u8>>);
        impl Read for NonSeekable {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.0.read(buf)
            }
        }
        impl Seek for NonSeekable {
            fn seek(&mut self, _: SeekFrom) -> std::io::Result<u64> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "not seekable",
                ))
            }
        }
        impl MediaSource for NonSeekable {
            fn is_seekable(&self) -> bool {
                false
            }
            fn byte_len(&self) -> Option<u64> {
                None
            }
        }

        let (s, _) = written("skip-nonseek-silent", &vec![0.0; 16_000], 1);
        let bytes = std::fs::read(&s).unwrap();

        let mut dec = Decoder::open(NonSeekable(Cursor::new(bytes.clone())), "audio/wav").unwrap();
        let mut lead = Vec::new();
        let (_, _, all_silent, _) = trim_lead(&mut dec, &mut lead, 1.0).unwrap();
        assert!(all_silent);
        assert!(!lead.is_empty(), "emitted a silent frame instead of empty");

        let download = Download::open(s.clone());
        let decoder = Decoder::open(NonSeekable(Cursor::new(bytes)), "audio/wav").unwrap();
        let shared = Arc::new(Shared::default());
        {
            let mut output = shared.output.lock().unwrap();
            (output.rate, output.channels, output.gain) = (decoder.rate, decoder.channels, 1.0);
        }
        let events = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&events);
        let (_, rx) = mpsc::channel();
        let mut engine = Engine::new(
            rx,
            Arc::clone(&shared),
            Box::new(move |e: PlayerEvent| log.lock().unwrap().push(format!("{e:?}"))),
        );
        engine.skip_silence = true;
        engine.begin(
            decoder,
            download,
            &test_opening(0, false, None, 0.0),
            0.0,
            None,
        );
        let mut run = Run {
            engine,
            shared,
            events,
            heard: Vec::new(),
        };
        run.play(|_, _| false);
        let _ = std::fs::remove_file(s);
        assert!(!run.heard.is_empty());
        assert_eq!(run.events(), ["Started", "Ended"]);
    }

    #[test]
    fn prepare_idle_timeout_wakes_and_expires_cleanly() {
        use std::time::Instant;
        let shared = Arc::new(Shared::default());
        let (_, rx) = mpsc::channel();
        let mut engine = Engine::new(rx, Arc::clone(&shared), Box::new(|_| {}));
        assert!(engine.idle());
        engine.prepare_until = Some(Instant::now() + Duration::from_secs(5));
        assert!(!engine.idle());
        let wait = engine.poll_wait();
        assert!(wait <= Duration::from_secs(5) && wait > Duration::from_secs(4));
        engine.prepare_until = Some(Instant::now() - Duration::from_millis(1));
        engine.expire_prepared();
        assert!(engine.prepare_until.is_none() && engine.stream.is_none() && engine.idle());

        let (a, _) = track("prepare-begin", 30, 1.0);
        let download = Download::open(a.clone());
        let decoder = Decoder::open(download.reader(), "").unwrap();
        engine.prepare_until = Some(Instant::now() + Duration::from_secs(8));
        engine.begin(
            decoder,
            download,
            &test_opening(0, false, None, 0.0),
            0.0,
            None,
        );
        let _ = std::fs::remove_file(a);
        assert!(engine.prepare_until.is_none());
        assert!(shared.output.lock().unwrap().loaded);
        engine.clear();
        assert!(!shared.output.lock().unwrap().loaded);
    }

    #[test]
    fn can_match_rate_rejects_destructive_downsampling_and_over_2x_upsampling() {
        assert!(can_match_rate(44_100, 48_000));
        assert!(can_match_rate(48_000, 44_100));
        assert!(can_match_rate(96_000, 48_000));
        assert!(can_match_rate(24_000, 48_000));
        assert!(can_match_rate(8_000, 8_000));

        assert!(!can_match_rate(44_100, 22_050));
        assert!(!can_match_rate(48_000, 16_000));
        assert!(!can_match_rate(16_000, 48_000));
        assert!(!can_match_rate(8_000, 44_100));
        assert!(!can_match_rate(0, 48_000));
        assert!(!can_match_rate(48_000, 0));
        assert!(!can_match_rate(384_001, 48_000));
    }

    #[test]
    fn blends_across_different_sample_rates() {
        for (rate_a, rate_b) in [(48_000u32, 44_100u32), (44_100u32, 48_000u32)] {
            let (a, first) = clicks_at(&format!("xrate-{rate_a}-{rate_b}-a"), 120.0, 42.0, rate_a);
            let (b, second) = clicks_at(&format!("xrate-{rate_a}-{rate_b}-b"), 126.0, 35.0, rate_b);
            let key_a = AutomixKey {
                key: format!("xa-{rate_a}-{rate_b}"),
                bytes: 2_000,
            };
            let key_b = AutomixKey {
                key: format!("xb-{rate_a}-{rate_b}"),
                bytes: 2_000,
            };
            let store = Arc::new(Mutex::new(AutomixMemory::default()));
            let mut run = Run::new_cached(&a, Some(key_a));
            run.engine.automix_store = Some(store.clone());
            run.queue_cached(&b, Transition::Automix, None, Some(key_b.clone()));
            run.play(|engine, _| engine.previous.is_some());

            let incoming = run.engine.track.as_ref().unwrap();
            assert!(
                incoming.resampler.is_some(),
                "{rate_a}->{rate_b}: resampled"
            );
            assert_eq!(incoming.output_rate(), rate_a);
            assert_eq!(incoming.native_rate(), rate_b);

            let (switch_at, next_warp) = {
                let o = run.shared.output.lock().unwrap();
                (
                    o.switch_at.unwrap() as usize,
                    o.next_warp.clone().expect("stretched across rates"),
                )
            };
            let blend = run.engine.blend as usize;
            assert!(blend > 0);

            run.play(|_, _| false);
            let pos = position(&run);
            assert_eq!(run.heard[..switch_at * 2], first[..switch_at * 2]);

            // Incoming clicks land on the stretched clock through the middle of the blend.
            let scale = f64::from(rate_a) / f64::from(rate_b);
            let margin = (0.05 * f64::from(rate_a)) as usize;
            let lo = switch_at + blend / 6;
            let hi = switch_at + blend * 5 / 6;
            let mut checked = 0usize;
            for i in 1..(second.len() / 2) {
                if second[i * 2] >= 0.1 && second[(i - 1) * 2] < 0.1 {
                    let beat = switch_at
                        + next_warp.curve.played_frames(i as f64 * scale).round() as usize;
                    if beat < lo + margin || beat + margin > hi {
                        continue;
                    }
                    let loudest = (beat - margin..=beat + margin)
                        .map(|f| run.heard[f * 2].abs())
                        .fold(0.0f32, f32::max);
                    assert!(loudest > 0.1, "{rate_a}->{rate_b}: silent beat at {beat}");
                    let edge = (beat - margin..=beat + margin)
                        .find(|&f| run.heard[f * 2].abs() >= loudest * 0.5)
                        .unwrap();
                    assert!(
                        edge.abs_diff(beat) <= 128,
                        "{rate_a}->{rate_b}: beat at {beat} landed at {edge}"
                    );
                    checked += 1;
                }
            }
            assert!(
                checked >= 4,
                "{rate_a}->{rate_b}: only checked {checked} beats"
            );
            assert!(
                (pos - 35.0).abs() < 0.05,
                "{rate_a}->{rate_b}: ended at {pos}s"
            );
            assert_eq!(run.events(), ["Started", "Advanced", "Ended"]);

            // Cached intro analysis stays at the incoming track's native sample rate.
            let cached_b = store
                .lock()
                .unwrap()
                .analyses(&key_b.key, key_b.bytes)
                .unwrap()
                .intro
                .unwrap();
            assert!(
                cached_b.frames.abs_diff(30 * rate_b as usize) < rate_b as usize / 2,
                "{rate_a}->{rate_b}: cached intro frames {} not native {rate_b}",
                cached_b.frames
            );

            // Seeking on the resampled track resets the resampler and stays in song time.
            if rate_a == 48_000 {
                let mut run_seek = Run::new(&a);
                run_seek.queue(&b, Transition::Automix, None);
                run_seek.play(|engine, _| engine.shared.output.lock().unwrap().advanced);
                run_seek.engine.check_advanced();
                assert!(run_seek.engine.track.as_ref().unwrap().resampler.is_some());
                run_seek.engine.seek(10.0);
                assert!(run_seek.engine.track.as_ref().unwrap().resampler.is_some());
                assert!((position(&run_seek) - 10.0).abs() < 0.1);
                let heard_at = run_seek.heard.len();
                run_seek.play(|_, heard| heard >= heard_at + rate_a as usize * 2);
                assert!((position(&run_seek) - 11.0).abs() < 0.1);
                run_seek.play(|_, _| false);
                assert!((position(&run_seek) - 35.0).abs() < 0.05);
                assert_eq!(run_seek.events(), ["Started", "Advanced", "Ended"]);
            }

            let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
        }
    }

    #[test]
    fn replans_when_next_sung_arrives_before_blend_start() {
        let rate = 16_000u32;
        let (a, _) = clicks_at("sung-replan-a", 120.0, 42.0, rate);
        let (b, _) = clicks_at("sung-replan-b", 126.0, 35.0, rate);
        let mut run = Run::new(&a);
        run.queue(&b, Transition::Automix, None);
        run.play(|engine, _| engine.previous.is_some());
        let before = run.engine.blend;
        assert!(
            before > 0 && before < 10 * u64::from(rate),
            "initial 4-bar blend with unknown voices, got {before}"
        );

        run.engine.update_next_sung(Sung {
            current: Some(vec![0.0..10.0]),
            next: Some(vec![25.0..34.0]),
            current_exact_ends: None,
        });
        let after = run.engine.blend;
        assert!(
            after > 14 * u64::from(rate),
            "upgraded to 8-bar blend once singing is known: {before} -> {after}"
        );

        run.play(|_, _| false);
        let pos = position(&run);
        let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
        assert!((pos - 35.0).abs() < 0.05, "ended at {pos}s");
        assert_eq!(run.events(), ["Started", "Advanced", "Ended"]);
    }

    #[test]
    fn refreshes_unmodelled_analyses_when_beat_model_arrives_before_planning() {
        let rate = 16_000u32;
        let (a, _) = clicks_at("bm-refresh-a", 120.0, 42.0, rate);
        let (b, _) = clicks_at("bm-refresh-b", 126.0, 35.0, rate);
        let mut run = Run::new(&a);
        run.queue(&b, Transition::Automix, None);
        {
            let next = run.engine.next.as_mut().unwrap();
            assert!(next.intro_analysis.is_some() && !next.intro_modelled);
            next.tail_analysis = next.intro_analysis.clone();
            next.tail_modelled = false;
        }

        run.engine.set_beat_tracker(Some(Arc::new(SilentTracker)));
        {
            let next = run.engine.next.as_ref().unwrap();
            assert!(
                next.tail_analysis.is_none(),
                "unmodelled tail cleared when beat model arrives"
            );
            assert!(
                next.intro_ask.is_some() && next.intro_analysis.is_none(),
                "intro beat-model task launched for already-opened lead"
            );
        }

        run.engine.set_beat_tracker(None);
        {
            let next = run.engine.next.as_ref().unwrap();
            assert!(
                next.intro_ask.is_none() && next.intro_analysis.is_some(),
                "clearing beat model cancels task and restores unseeded analysis"
            );
        }

        // Installing a tracker again completes intro beat scanning off-thread via poll_next.
        run.engine.set_beat_tracker(Some(Arc::new(BeatlessTracker)));
        for _ in 0..500 {
            run.engine.poll_next();
            if run
                .engine
                .next
                .as_ref()
                .is_some_and(|n| n.intro_ask.is_none())
            {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        {
            let next = run.engine.next.as_ref().unwrap();
            assert!(
                next.intro_ask.is_none() && next.intro_modelled && next.intro_analysis.is_some(),
                "async beat-intro worker delivers modelled intro analysis via poll_next"
            );
        }

        drop(run);
        let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
    }

    #[test]
    fn refresh_next_intro_beats_uses_queued_speed_not_pending_engine_speed() {
        let rate = 16_000u32;
        let (a, _) = clicks_at("bm-speed-a", 120.0, 42.0, rate);
        let (b, _) = clicks_at("bm-speed-b", 126.0, 35.0, rate);
        let key_b = AutomixKey {
            key: "bm-speed-b".into(),
            bytes: 1_000,
        };
        let store = Arc::new(Mutex::new(AutomixMemory::default()));
        let mut run = Run::new(&a);
        run.engine.automix_store = Some(store.clone());
        run.engine.set_speed(0.8);
        run.queue_cached(&b, Transition::Automix, None, Some(key_b.clone()));
        // Simulate deferred `set_speed(1.0)` mid-blend: `engine.speed` is 1.0, `next.speed` 0.8.
        run.engine.speed = 1.0;

        run.engine.set_beat_tracker(Some(Arc::new(BeatlessTracker)));
        {
            let next = run.engine.next.as_ref().unwrap();
            assert_eq!(next.speed, 0.8);
            assert!(
                next.intro_ask.is_none(),
                "must not model speed-stretched lead audio"
            );
        }

        // Same guard on `poll_next()` when a tracker is already installed before opening finishes.
        run.start_opening_cached(&b, Transition::Automix, None, Some(key_b.clone()));
        run.open();
        {
            let next = run.engine.next.as_ref().unwrap();
            assert!(
                next.intro_ask.is_none(),
                "poll_next must not model speed-stretched lead audio"
            );
        }
        assert!(
            store
                .lock()
                .unwrap()
                .analyses(&key_b.key, key_b.bytes)
                .is_none(),
            "speed-stretched intro never persisted"
        );

        drop(run);
        let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
    }

    #[test]
    fn short_cross_rate_tail_caps_rounding_overshoot_for_cache_hit() {
        let mut meter = Meter::new(48_000, 4_800, 1.0);
        meter.add_mono(&[0.1f32; 4_800]);
        let mut analysis = meter.analysis(4_800, None, None, None);
        analysis.frames = 480_002;
        assert_eq!(scale_analysis(&analysis, 48_000, 44_100).frames, 441_002);
        let capped = scale_tail_for_save(&analysis, 48_000, 44_100, Some(441_001));
        assert_eq!(capped.frames, 441_001);
        // Same-rate or larger discrepancies stay untouched.
        assert_eq!(
            scale_tail_for_save(&analysis, 48_000, 48_000, Some(480_001)).frames,
            480_002
        );
        assert_eq!(
            scale_tail_for_save(&analysis, 48_000, 44_100, Some(441_000)).frames,
            441_002
        );
    }

    #[test]
    fn held_keeps_samples_exact_and_frees_on_seek() {
        let (a, _) = track("held-exact-a", 31, 10.0);
        let (b, _) = track("held-exact-b", 32, 10.0);
        let mut run = run_loaded(&a, 0.0, true);
        assert_eq!(run.engine.held.blocks.capacity(), 0, "starts empty");
        run.queue(&b, Transition::Automix, None);
        assert_eq!(
            run.engine.held.blocks.capacity(),
            0,
            "queueing defers held allocation until samples arrive"
        );
        run.engine.drop_next();
        run.engine
            .held
            .extend_from_f32(&[0.25; 3 * HELD_BLOCK_SAMPLES]);
        run.engine.seek(1.0);
        assert!(run.engine.held.is_empty());
        assert_eq!(run.engine.held.blocks.capacity(), 0, "seek frees held");

        // Loud peaks and sub-16-bit detail come back bit for bit, across blocks.
        let exact: Vec<f32> = (0..10_000)
            .map(|i| match i % 4 {
                0 => 2.5,
                1 => -1.5e-7,
                2 => i as f32 / 10_000.0,
                _ => -0.999_999,
            })
            .collect();
        let mut pcm = HeldPcm::new();
        for chunk in exact.chunks(1_001) {
            pcm.extend_from_f32(chunk);
        }
        let mut pulled = Vec::new();
        assert_eq!(pcm.pull_f32(3, &mut pulled, 5_000), 5_000);
        assert_eq!(pulled, exact[3..5_003]);
        let mut back = VecDeque::new();
        pcm.drain_into_deque(pcm.len(), &mut back);
        assert_eq!(Vec::from(back), exact);
        let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
    }

    #[test]
    fn steady_playback_sleeps_until_the_queue_wants_topping_up() {
        use super::super::{IDLE_POLL, REFILL_SECS};
        let (a, _) = track("steady-wait", 33, 10.0);
        let run = run_loaded(&a, 0.0, false);
        let full = samples_in(BUFFER_AHEAD_SECS, 8_000, 1);
        run.shared.output.lock().unwrap().samples = vec![0.0; full].into();
        let wait = run.engine.playing_wait().as_secs_f64();
        assert!(
            (wait - (BUFFER_AHEAD_SECS - REFILL_SECS)).abs() < 1e-3,
            "{wait}"
        );
        // A switch about to be heard keeps the short poll for its Advanced event.
        run.shared.output.lock().unwrap().switch_at = Some(1);
        assert_eq!(run.engine.playing_wait(), IDLE_POLL);
        let _ = std::fs::remove_file(a);
    }

    #[test]
    fn open_next_reopen_keeps_paced_upcoming_stream_alive() {
        use crate::audio::Source;
        let mut samples = vec![0.0f32; 800];
        samples.extend((0..(70 * 8_000 - 800)).map(|i| ((i as f32) * 0.05).sin() * 0.5));
        let (path, _) = written_at("open-next-upcoming", &samples, 8_000, 1);
        let wav = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(
            wav.len() > 1024 * 1024,
            "stream must extend past the 1 MiB head supplied for offline analysis"
        );

        for (transition, skip_silence) in
            [(Transition::Gapless, true), (Transition::Automix, false)]
        {
            let source = Source {
                url: "https://rr1.googlevideo.com/videoplayback?itag=251&clen=1120044&lmt=1700000000000000"
                    .into(),
                size: wav.len() as u64,
                headers: Vec::new(),
                head: wav[..1024 * 1024].to_vec(),
                sabr: None,
            };
            let download = Download::start_upcoming(
                source,
                Box::new(|_| Err("no network in unit test".into())),
                None,
                false,
            );
            let mut opened = open_next(
                Arc::clone(&download),
                "audio/wav",
                transition,
                1.0,
                skip_silence,
                None,
                None,
                None,
                None,
                None,
                Weak::new(),
            )
            .expect("open_next should reopen without abandoning stream");
            // Wake the parked stream-download thread to prove abandoned did not latch.
            download.set_paused(true);
            thread::sleep(Duration::from_millis(25));
            download.set_paused(false);
            thread::sleep(Duration::from_millis(25));
            let mut decoded = Vec::new();
            let step = opened
                .decoder
                .decode_next(&mut decoded)
                .expect("reopened decoder keeps reading after stream-download wakes");
            assert!(matches!(step, Decoded::Samples) && !decoded.is_empty());
            if skip_silence {
                assert!(opened.skipped_frames >= 800);
            } else {
                assert!(opened.intro.is_some());
            }
            drop(opened);
            download.cancel();
        }
    }

    #[test]
    fn engine_unloads_beat_model_on_idle_stop_and_trim_and_guards_stopped_reopen() {
        use std::sync::atomic::AtomicUsize;
        use std::time::Instant;

        struct CountingTracker {
            unloads: AtomicUsize,
            idle_unloads: AtomicUsize,
            defer_once: AtomicBool,
        }
        impl BeatTracking for CountingTracker {
            fn seed(&self, _: &[f32], _: &AtomicBool) -> Result<Option<Seed>, String> {
                Ok(None)
            }
            fn unload(&self) {
                self.unloads.fetch_add(1, Ordering::Relaxed);
            }
            fn unload_if_idle(&self, _: Instant, _: Duration) -> Option<Duration> {
                self.idle_unloads.fetch_add(1, Ordering::Relaxed);
                if self.defer_once.swap(false, Ordering::Relaxed) {
                    Some(Duration::from_secs(5))
                } else {
                    None
                }
            }
        }

        let shared = Arc::new(Shared::default());
        let (_, rx) = mpsc::channel();
        let mut engine = Engine::new(rx, Arc::clone(&shared), Box::new(|_| {}));
        let tracker = Arc::new(CountingTracker {
            unloads: AtomicUsize::new(0),
            idle_unloads: AtomicUsize::new(0),
            defer_once: AtomicBool::new(true),
        });
        engine.set_beat_tracker(Some(tracker.clone()));
        engine.note_beat_ask_finished();
        assert!(engine.beat_model_unload_at.is_some());
        assert!(!engine.idle());

        // When tracker reports remaining idle time, engine re-arms instead of giving up.
        engine.beat_model_unload_at = Some(Instant::now() - Duration::from_millis(1));
        engine.expire_beat_model();
        assert_eq!(tracker.idle_unloads.load(Ordering::Relaxed), 1);
        assert!(engine.beat_model_unload_at.is_some());

        engine.beat_model_unload_at = Some(Instant::now() - Duration::from_millis(1));
        engine.expire_beat_model();
        assert_eq!(tracker.idle_unloads.load(Ordering::Relaxed), 2);
        assert!(engine.beat_model_unload_at.is_none());

        engine.trim_idle();
        assert_eq!(tracker.unloads.load(Ordering::Relaxed), 1);

        shared.output.lock().unwrap().samples.extend([1.0; 512]);
        engine.clear();
        assert_eq!(tracker.unloads.load(Ordering::Relaxed), 2);
        assert_eq!(shared.output.lock().unwrap().samples.capacity(), 0);

        // Stopped engine never opens a WASAPI stream when device_lost fires.
        shared.device_lost.store(true, Ordering::Relaxed);
        engine.reopen_lost_device();
        assert!(engine.stream.is_none());
        assert!(!shared.device_lost.load(Ordering::Relaxed));

        // Paused engine with a loaded track also stays closed when device_lost fires.
        let (a, _) = track("reopen-paused-guard", 33, 1.0);
        let dl = Download::open(a.clone());
        let dec = Decoder::open(dl.reader(), "").unwrap();
        engine.begin(dec, dl, &test_opening(0, false, None, 1.0), 0.0, None);
        shared.paused.store(true, Ordering::Relaxed);
        shared.device_lost.store(true, Ordering::Relaxed);
        engine.retry_at = Some(Instant::now() - Duration::from_millis(1));
        engine.reopen_lost_device();
        assert!(engine.stream.is_none());
        assert!(engine.retry_at.is_none());
        assert!(!shared.device_lost.load(Ordering::Relaxed));
        let _ = std::fs::remove_file(a);
    }

    #[test]
    fn playing_format_tracks_slots_across_transition_undo_and_stop() {
        use crate::audio::{Normalise, PlayingFormat};
        let (a, _) = track("fmt-slots-a", 41, 10.0);
        let (b, _) = track("fmt-slots-b", 42, 10.0);
        let size_a = std::fs::metadata(&a).unwrap().len();
        let size_b = std::fs::metadata(&b).unwrap().len();

        let shared = Arc::new(Shared::default());
        let (_, rx) = mpsc::channel();
        let mut engine = Engine::new(rx, Arc::clone(&shared), Box::new(|_| {}));
        let (tx, _player_rx) = mpsc::channel();
        let player = crate::audio::Player {
            tx: Arc::new(tx),
            shared: Arc::clone(&shared),
        };
        assert_eq!(player.playing_format(0), None);
        assert_eq!(player.playing_format(1), None);

        let dl_a = Download::open(a.clone());
        let dec_a = Decoder::open(dl_a.reader(), "").unwrap();
        {
            let mut output = shared.output.lock().unwrap();
            (output.rate, output.channels, output.gain) = (dec_a.rate, dec_a.channels, 1.0);
        }
        *shared.download.lock().unwrap() = Some(Arc::clone(&dl_a));
        engine.begin(
            dec_a,
            dl_a,
            &test_opening(1, false, Some(6.0), 0.0),
            0.0,
            None,
        );
        shared.output.lock().unwrap().gain = 1.0;
        shared.device_output_rate.store(48_000, Ordering::Relaxed);

        let mut run = Run {
            engine,
            shared,
            events: Arc::new(Mutex::new(Vec::new())),
            heard: Vec::new(),
        };

        assert_eq!(
            player.playing_format(1),
            Some(PlayingFormat {
                sample_rate: 8_000,
                channels: 1,
                bit_depth: Some(16),
                file_size: size_a,
                from_copy: false,
                gain: Some(Normalise::Normal.apply(loudness_gain(Some(6.0)))),
                output_rate: Some(48_000),
            })
        );
        assert_eq!(player.playing_format(2), None);

        // queue next with crossfade and confirm it appears in the next slot once open
        run.engine.queue(
            test_opening(2, true, Some(-3.0), 0.0),
            Download::open(b.clone()),
            Transition::Crossfade(1.0, FadeCurve::EqualPower),
            Sung::default(),
            None,
        );
        run.open();
        assert_eq!(
            player.playing_format(2),
            Some(PlayingFormat {
                sample_rate: 8_000,
                channels: 1,
                bit_depth: Some(16),
                file_size: size_b,
                from_copy: true,
                gain: Some(Normalise::Normal.apply(loudness_gain(Some(-3.0)))),
                output_rate: Some(48_000),
            })
        );

        // play into the queued transition so item 1 is heard and item 2 is producing
        run.play(|engine, _| engine.previous.is_some());
        assert_eq!(player.playing_format(1).unwrap().file_size, size_a);
        assert_eq!(player.playing_format(2).unwrap().file_size, size_b);
        assert!(!player.playing_format(1).unwrap().from_copy);
        assert!(player.playing_format(2).unwrap().from_copy);

        // live normalisation switches update gain without touching the engine
        player.set_normalise(Normalise::Off);
        assert_eq!(player.playing_format(1).unwrap().gain, None);
        assert_eq!(player.playing_format(2).unwrap().gain, None);
        player.set_normalise(Normalise::Quiet);
        assert_eq!(
            player.playing_format(1).unwrap().gain,
            Some(Normalise::Quiet.apply(loudness_gain(Some(6.0))))
        );
        assert_eq!(
            player.playing_format(2).unwrap().gain,
            Some(Normalise::Quiet.apply(loudness_gain(Some(-3.0))))
        );
        player.set_normalise(Normalise::Normal);

        // undoing the switch drops item 2 and keeps item 1 in heard/producing
        assert!(run.engine.undo_switch());
        run.engine.sync_formats();
        assert!(player.playing_format(1).is_some());
        assert_eq!(player.playing_format(2), None);

        // re-queueing item 3 and advancing promotes it to heard and drops item 1
        run.engine.queue(
            test_opening(3, true, None, 0.0),
            Download::open(b.clone()),
            Transition::Crossfade(1.0, FadeCurve::EqualPower),
            Sung::default(),
            None,
        );
        run.open();
        run.play(|engine, _| engine.previous.is_some());
        run.play(|engine, _| engine.previous.is_none());
        assert_eq!(player.playing_format(1), None);
        assert!(player.playing_format(3).is_some());

        // stopping clears all slots and closing the stream resets device_output_rate
        run.engine.clear();
        assert_eq!(player.playing_format(3), None);
        run.engine.close_stream();
        assert_eq!(run.shared.device_output_rate.load(Ordering::Relaxed), 0);

        drop(run);
        let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
    }

    #[test]
    fn playing_format_keeps_native_sample_rate_while_resampler_is_active() {
        let samples_a = vec![0.1f32; 48_000 * 3 / 2 * 2];
        let samples_b = vec![0.2f32; 44_100 * 3 * 2];
        let (a, _) = written_at("fmt-resample-a", &samples_a, 48_000, 2);
        let (b, _) = written_at("fmt-resample-b", &samples_b, 44_100, 2);

        let shared = Arc::new(Shared::default());
        let (_, rx) = mpsc::channel();
        let mut engine = Engine::new(rx, Arc::clone(&shared), Box::new(|_| {}));
        let (tx, _player_rx) = mpsc::channel();
        let player = crate::audio::Player {
            tx: Arc::new(tx),
            shared: Arc::clone(&shared),
        };
        let dl_a = Download::open(a.clone());
        let dec_a = Decoder::open(dl_a.reader(), "").unwrap();
        {
            let mut output = shared.output.lock().unwrap();
            (output.rate, output.channels, output.gain) = (dec_a.rate, dec_a.channels, 1.0);
        }
        *shared.download.lock().unwrap() = Some(Arc::clone(&dl_a));
        engine.begin(dec_a, dl_a, &test_opening(10, false, None, 0.0), 0.0, None);
        shared.output.lock().unwrap().gain = 1.0;

        let mut run = Run {
            engine,
            shared,
            events: Arc::new(Mutex::new(Vec::new())),
            heard: Vec::new(),
        };
        run.engine.queue(
            test_opening(20, false, None, 0.0),
            Download::open(b.clone()),
            Transition::Gapless,
            Sung::default(),
            None,
        );
        run.open();
        run.play(|engine, _| engine.previous.is_some());

        // cross-rate switch resamples 44.1 kHz to 48 kHz while reporting native 44.1 kHz
        let active = run.engine.track.as_ref().unwrap();
        assert!(active.resampler.is_some());
        assert_eq!(active.output_rate(), 48_000);
        assert_eq!(player.playing_format(10).unwrap().sample_rate, 48_000);
        let next_fmt = player.playing_format(20).unwrap();
        assert_eq!(next_fmt.sample_rate, 44_100);
        assert_eq!(next_fmt.channels, 2);
        assert_eq!(next_fmt.bit_depth, Some(16));

        run.play(|engine, _| engine.previous.is_none());
        assert_eq!(player.playing_format(10), None);
        assert_eq!(player.playing_format(20).unwrap().sample_rate, 44_100);

        drop(run);
        let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
    }

    #[test]
    fn playing_format_from_copy_marks_copies_not_streams() {
        use crate::audio::Source;
        let (path, _) = written_at("fmt-copy-src", &[0.25; 4_000], 8_000, 1);
        let wav = std::fs::read(&path).unwrap();

        let shared = Arc::new(Shared::default());
        let (_, rx) = mpsc::channel();
        let mut engine = Engine::new(rx, Arc::clone(&shared), Box::new(|_| {}));
        let (tx, _player_rx) = mpsc::channel();
        let player = crate::audio::Player {
            tx: Arc::new(tx),
            shared: Arc::clone(&shared),
        };

        // uncached stream stays from_copy = false
        let stream_dl = Download::start_shared(
            Source {
                url: "https://rr1.googlevideo.com/videoplayback?itag=251&clen=8044".into(),
                size: wav.len() as u64,
                headers: Vec::new(),
                head: wav.clone(),
                sabr: None,
            },
            Box::new(|_| Err("no network in unit test".into())),
            None,
            false,
            None,
            None,
        );
        let dec = Decoder::open(stream_dl.reader(), "audio/wav").unwrap();
        engine.begin(
            dec,
            Arc::clone(&stream_dl),
            &test_opening(1, false, None, 0.0),
            0.0,
            None,
        );
        let fmt = player.playing_format(1).unwrap();
        assert!(!fmt.from_copy);
        assert_eq!(fmt.file_size, wav.len() as u64);
        stream_dl.cancel();

        // opening directly from a disk play-cache file sets from_copy via Opening
        let file_dl = Download::open(path.clone());
        let dec = Decoder::open(file_dl.reader(), "audio/wav").unwrap();
        engine.begin(dec, file_dl, &test_opening(2, true, None, 0.0), 0.0, None);
        assert!(player.playing_format(2).unwrap().from_copy);

        // repeat-one reuse of a held in-memory download sets opening.from_copy = true
        let held_url = "https://rr1.googlevideo.com/videoplayback?itag=251&clen=held";
        let held_dl = Download::start_shared(
            Source {
                url: held_url.into(),
                size: wav.len() as u64,
                headers: Vec::new(),
                head: wav.clone(),
                sabr: None,
            },
            Box::new(|_| Err("no network in unit test".into())),
            None,
            false,
            None,
            None,
        );
        for _ in 0..500 {
            if held_dl.whole(held_url) {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert!(held_dl.whole(held_url));
        *shared.download.lock().unwrap() = Some(Arc::clone(&held_dl));
        let (reused, opening) = player.start(
            crate::audio::StreamSpec {
                input: crate::audio::Input::Stream(Box::new(crate::audio::StreamInput {
                    source: Source {
                        url: held_url.into(),
                        size: wav.len() as u64,
                        headers: Vec::new(),
                        head: Vec::new(),
                        sabr: None,
                    },
                    refresh: Box::new(|_| Err("no network in unit test".into())),
                    keep: None,
                    transfer: None,
                    redirected_url: None,
                })),
                opening: test_opening(5, false, None, 0.0),
            },
            true,
        );
        assert!(Arc::ptr_eq(&reused, &held_dl));
        assert!(opening.from_copy);

        drop(engine);
        drop(held_dl);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn set_beat_tracker_swap_drops_stale_asks_and_ignores_late_reply() {
        use std::sync::atomic::AtomicUsize;

        struct GatedSeedTracker {
            period_secs: f64,
            started: AtomicBool,
            release: AtomicBool,
            finished: AtomicBool,
            saw_cancel: AtomicBool,
            calls: AtomicUsize,
            unloads: AtomicUsize,
        }
        impl BeatTracking for GatedSeedTracker {
            fn seed(&self, _mel: &[f32], cancel: &AtomicBool) -> Result<Option<Seed>, String> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                self.started.store(true, Ordering::Release);
                while !self.release.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(1));
                }
                self.saw_cancel
                    .store(cancel.load(Ordering::Relaxed), Ordering::Release);
                let count = (10.0 / self.period_secs) as usize;
                let times = (0..count)
                    .map(|i| 0.1 + i as f64 * self.period_secs)
                    .collect();
                let downbeats = (0..count / 4)
                    .map(|i| 0.1 + (i * 4) as f64 * self.period_secs)
                    .collect();
                self.finished.store(true, Ordering::Release);
                Ok(Some(Seed {
                    times,
                    downbeats,
                    gap: Some(self.period_secs),
                }))
            }
            fn unload(&self) {
                self.unloads.fetch_add(1, Ordering::Relaxed);
            }
        }

        let rate = 16_000u32;
        let (a, _) = clicks_at("bm-swap-a", 120.0, 12.0, rate);
        let (b, _) = clicks_at("bm-swap-b", 120.0, 10.0, rate);
        let mut run = Run::new(&a);
        let old = Arc::new(GatedSeedTracker {
            period_secs: 0.4,
            started: AtomicBool::new(false),
            release: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            saw_cancel: AtomicBool::new(false),
            calls: AtomicUsize::new(0),
            unloads: AtomicUsize::new(0),
        });
        let new = Arc::new(GatedSeedTracker {
            period_secs: 0.75,
            started: AtomicBool::new(false),
            release: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            saw_cancel: AtomicBool::new(false),
            calls: AtomicUsize::new(0),
            unloads: AtomicUsize::new(0),
        });

        run.engine.set_beat_tracker(Some(old.clone()));
        run.queue(&b, Transition::Automix, None);
        for _ in 0..500 {
            if old.started.load(Ordering::Acquire) {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert!(old.started.load(Ordering::Acquire));

        // attach an in-flight tail ask too so we verify both asks cancel on swap
        let tail_cancel = Arc::new(AtomicBool::new(false));
        let (_tail_tx, tail_rx) = mpsc::channel();
        {
            let next = run.engine.next.as_mut().unwrap();
            assert!(next.intro_ask.is_some());
            next.tail_ask = Some(BeatAsk {
                meter: Some(Meter::new(rate, 16_000, 1.0)),
                frames: 16_000,
                tone: None,
                start: 0.0,
                unseeded: None,
                rx: tail_rx,
                cancel: Arc::clone(&tail_cancel),
                sound_end: None,
                saveable: false,
            });
        }

        // swapping to a distinct tracker drops stale asks and starts fresh on the new one
        run.engine.set_beat_tracker(Some(new.clone()));
        assert_eq!(old.unloads.load(Ordering::Relaxed), 1);
        assert!(tail_cancel.load(Ordering::Relaxed));
        {
            let next = run.engine.next.as_ref().unwrap();
            assert!(next.tail_ask.is_none());
            assert!(next.tail_analysis.is_none());
            assert!(next.intro_ask.is_some());
        }

        // release the old worker first and prove its late send cannot settle the new ask
        old.release.store(true, Ordering::Release);
        for _ in 0..500 {
            if old.finished.load(Ordering::Acquire) {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert!(old.finished.load(Ordering::Acquire));
        assert!(old.saw_cancel.load(Ordering::Acquire));
        thread::sleep(Duration::from_millis(15));
        run.engine.poll_next();
        {
            let next = run.engine.next.as_ref().unwrap();
            assert!(next.intro_ask.is_some());
            assert!(!next.intro_modelled);
            assert!(next.intro_analysis.is_none());
        }

        // releasing the new worker delivers its 0.75 s beat period cleanly
        new.release.store(true, Ordering::Release);
        for _ in 0..500 {
            run.engine.poll_next();
            if run
                .engine
                .next
                .as_ref()
                .is_some_and(|n| n.intro_ask.is_none())
            {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(new.calls.load(Ordering::Relaxed), 1);
        let next = run.engine.next.as_ref().unwrap();
        assert!(next.intro_modelled);
        let period = next
            .intro_analysis
            .as_ref()
            .and_then(|a| a.beats.as_ref())
            .expect("new tracker seeded beats")
            .period;
        assert!(
            (period - 0.75 * f64::from(rate)).abs() < 1.0,
            "expected new tracker period, got {period}"
        );

        drop(run);
        let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
    }

    #[test]
    fn resolve_decks_fallback_uses_outgoing_song_frames() {
        let rate = 8_000u32;
        let outgoing = Stretch::new(&[(0.0, 1.0), (16_000.0, 1.2)]).unwrap();
        let incoming = Stretch::new(&[(0.0, 1.0), (16_000.0, 1.0)]).unwrap();
        let decks = automix::Decks {
            outgoing: outgoing.clone(),
            incoming,
        };
        // 8 kHz is outside Stretch::Reader::RATES, triggering the short crossfade fallback.
        let blend_frames = 16_000usize;
        let start_in_held = 2_000usize;
        let resolved = resolve_decks(
            blend_frames,
            Style::Blend { trade: None },
            Some(&decks),
            start_in_held,
            rate,
        );
        let expected_covered = outgoing.song_frames(blend_frames as f64).round() as usize;
        let expected_short = expected_covered.min((0.5 * f64::from(rate)) as usize);
        assert_eq!(resolved.frames, expected_short);
        assert_eq!(
            resolved.start_in_held,
            start_in_held + expected_covered - expected_short
        );
        assert!(resolved.outgoing_deck.is_none() && resolved.incoming_deck.is_none());
    }

    #[test]
    fn feed_meters_protects_phase_inverted_stereo_via_audible_mix() {
        let rate = 48_000u32;
        let frames = 24_000usize;
        let mut inverted = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let s = 0.5 * (std::f32::consts::TAU * 440.0 * i as f32 / rate as f32).sin();
            inverted.push(s);
            inverted.push(-s);
        }
        let mut meter = Meter::new(rate, frames, 1.0);
        let mut tone = ToneMeter::new(f64::from(rate));
        let mut mel = None;
        let mut music = MusicSamples::new(f64::from(rate), frames, false);
        let (mut mono, mut left) = (Vec::new(), Vec::new());
        feed_meters(
            &inverted, 2, &mut mono, &mut left, &mut meter, &mut tone, &mut mel, &mut music,
        );
        let analysis = meter.analysis(frames, None, None, tone.and_then(|t| t.tone()));
        assert!(
            analysis.has_energy() && analysis.loud_db.unwrap() > -20.0,
            "phase-inverted stereo should stay audible in meter: {:?}",
            analysis.loud_db
        );
        let audio = music.unwrap().finish(frames).unwrap();
        assert!(!VocalAudio::is_quiet(&audio.mono));
    }

    #[test]
    fn intro_vocal_audio_survives_a_decode_past_the_window() {
        // 30 s at 22.05 kHz is no whole number of 1152-frame WAV packets.
        let rate = 22_050u32;
        let (path, _) = clicks_at("intro-overshoot", 120.0, 40.0, rate);
        let mut decoder = Decoder::open(Download::open(path.clone()).reader(), "").unwrap();
        let ch = decoder.channels;
        let wanted_frames = samples_in(automix::INTRO_SECS, rate, ch) / ch;
        let collected = collect_intro(
            &mut decoder,
            &mut Vec::new(),
            false,
            rate,
            ch,
            1.0,
            false,
            Some(true),
            None,
        )
        .unwrap();
        assert!(collected.frames > wanted_frames, "decode should overshoot");
        let audio = collected.music.expect("intro vocal audio");
        assert_eq!(audio.mono.len(), wanted_frames);
        assert_eq!(audio.side.map(|s| s.len()), Some(wanted_frames));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn vocal_tracker_scans_and_caches_cues_alongside_beats() {
        use super::super::vocal_spectrum::EVENTS_OUTPUT;
        use std::sync::atomic::AtomicUsize;

        struct FakeVocals {
            calls: AtomicUsize,
            unloads: AtomicUsize,
        }
        impl VocalTracking for FakeVocals {
            fn has_refinement(&self) -> bool {
                false
            }
            fn predict_events(
                &self,
                _spectrum: &[f32],
                _cancel: &AtomicBool,
            ) -> Result<Vec<f32>, String> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                Ok(vec![0.0; EVENTS_OUTPUT])
            }
            fn predict_vocals(
                &self,
                _spectrum: &[f32],
                _cancel: &AtomicBool,
            ) -> Result<Vec<f32>, String> {
                Err("refinement disabled".into())
            }
            fn unload(&self) {
                self.unloads.fetch_add(1, Ordering::Relaxed);
            }
        }

        let rate = 22_050u32;
        let (a, _) = clicks_at("vocal-a", 120.0, 12.0, rate);
        let (b, _) = clicks_at("vocal-b", 120.0, 12.0, rate);
        let key_b = AutomixKey {
            key: "vocal-b-key".into(),
            bytes: 2_000,
        };
        let store = Arc::new(Mutex::new(AutomixMemory::default()));
        let vocals = Arc::new(FakeVocals {
            calls: AtomicUsize::new(0),
            unloads: AtomicUsize::new(0),
        });
        let mut run = Run::new(&a);
        run.engine.automix_store = Some(store.clone());
        run.engine.set_vocal_tracker(Some(vocals.clone()));
        run.queue_cached(&b, Transition::Automix, None, Some(key_b.clone()));
        for _ in 0..500 {
            run.engine.poll_next();
            if run
                .engine
                .next
                .as_ref()
                .is_some_and(|n| n.intro_vocal_ask.is_none())
            {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert!(vocals.calls.load(Ordering::Relaxed) >= 1);
        let intro = run
            .engine
            .next
            .as_ref()
            .and_then(|n| n.intro_analysis.as_ref())
            .expect("intro analysis present");
        assert!(intro.cues.is_some());
        assert_eq!(intro.voice, Some(Voice::Unsung));
        let cached = store
            .lock()
            .unwrap()
            .analyses(&key_b.key, key_b.bytes)
            .expect("vocal intro saved to store");
        assert!(
            cached
                .intro
                .as_ref()
                .and_then(|i| i.cues.as_ref())
                .is_some()
        );

        run.engine.set_vocal_tracker(None);
        assert_eq!(vocals.unloads.load(Ordering::Relaxed), 1);

        drop(run);
        let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
    }
}
