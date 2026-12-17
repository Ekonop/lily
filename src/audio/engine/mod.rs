//! The engine thread: decodes the current track into the sample queue and moves
//! cleanly onto the queued one (gapless, crossfade, or Automix), or fades skips.

mod automix;
mod beat_mel;
mod device;
mod fft;
mod gapless;
mod music_cues;
mod resample;
mod stretch;
mod tone;
mod vocal_spectrum;

pub use automix::{AutomixAnalyses, BeatTracking, Seed, seed as automix_seed};
pub(super) use automix::{
    BEAT_MODEL_SECS as AUTOMIX_BEAT_MODEL_SECS, TAIL_SECS as AUTOMIX_TAIL_SECS,
};
#[cfg(test)]
pub use beat_mel::BeatMel;
pub(crate) use resample::has_avx2_fma;
#[cfg(target_arch = "x86_64")]
pub(crate) use resample::hsum_f32x8_avx2;
pub(super) use stretch::Stretch;
pub use vocal_spectrum::VocalTracking;

use std::{
    sync::{
        Arc, PoisonError,
        atomic::Ordering,
        mpsc::{self, Receiver, RecvTimeoutError},
    },
    time::{Duration, Instant},
};

use gapless::{Fade, HeldPcm, IncomingDeck, Next, PlannedAutomix};
use resample::PlaybackResampler;
use vocal_spectrum::SingingReader;

use super::{
    AutomixKey, AutomixStore, Command, Opening, PlayerEvent, Shared, TrackFormat,
    decode::{Decoded, Decoder},
    loudness_gain,
    opus::MAX_FRAME,
    source::Download,
};

const BUFFER_AHEAD_SECS: f64 = 2.5;
/// Steady playback sleeps until the queue drains to this, then tops it up in one go.
const REFILL_SECS: f64 = 1.5;
/// Decoded frames batched into `scratch` per `shared.output` push during steady playback.
const DECODE_BATCH_FRAMES: usize = 16_384;
const IDLE_POLL: Duration = Duration::from_millis(20);
/// Drop a prepared silent stream if nothing loads in time.
const PREPARE_IDLE: Duration = Duration::from_secs(8);
// Drop an idle WASAPI stream shortly after stopping so reverb can fade out cleanly.
const STOP_CLOSE_AFTER: Duration = Duration::from_secs(2);
// Close an already-silent stopped stream promptly instead of holding the audio device for 2 s.
const STOP_CLOSE_QUICK: Duration = Duration::from_millis(50);
// Unload the Beat This! weights and worker pool once no beat task has run for 15 s.
const BEAT_MODEL_IDLE: Duration = Duration::from_secs(15);
// Unload vocal event and refinement weights after 15 s idle.
const VOCAL_MODEL_IDLE: Duration = Duration::from_secs(15);
/// About -60 dBFS: quieter than this, a frame counts as silence.
const SILENCE: f32 = 0.001;

/// Averages interleaved `src` (`channels >= 1`) into `dst`, one sample per frame.
fn downmix_mono(src: &[f32], channels: usize, dst: &mut [f32]) {
    let frames = dst.len();
    if channels == 1 {
        dst.copy_from_slice(&src[..frames]);
    } else if channels == 2 {
        for (out, frame) in dst.iter_mut().zip(src.as_chunks::<2>().0) {
            *out = 0.5 * (frame[0] + frame[1]);
        }
    } else {
        let inv = 1.0 / channels as f32;
        for (out, frame) in dst.iter_mut().zip(src.chunks_exact(channels)) {
            *out = frame.iter().sum::<f32>() * inv;
        }
    }
}

/// Periodic Hann sample `n` of `len`, scaled by `scale`.
fn periodic_hann(n: usize, len: usize, scale: f64) -> f32 {
    ((0.5 - 0.5 * (std::f64::consts::TAU * n as f64 / len as f64).cos()) * scale) as f32
}

struct LeadTrim {
    skipped: usize,
    limit: usize,
    saw_samples: bool,
}

impl LeadTrim {
    fn new(speed: f64, rate: u32) -> Self {
        Self {
            skipped: 0,
            limit: gapless::samples_in(crate::audio::SILENCE_TRIM_SECS / speed, rate, 1),
            saw_samples: false,
        }
    }
}

struct Track {
    decoder: Decoder,
    download: Arc<Download>,
    item_id: u64,
    from_copy: bool,
    loudness_gain: f32,
    /// Lazy cross-rate resampler when sharing an output stream at another rate.
    resampler: Option<PlaybackResampler>,
    finished: bool,
    started: bool,
    /// Incremental leading-silence trim, cleared once sound starts or the cap hits.
    lead_trim: Option<LeadTrim>,
    /// Stretch speed the decoder is running at.
    speed: f64,
    /// Set when leading-silence trimming hit EOF on an all-silent track.
    all_silent: bool,
    /// Set once trailing silence has been trimmed at EOF.
    trimmed: bool,
    /// Set once any sample of this track reached `output.samples`.
    spilled: bool,
    // Leading silent frames left to drop from a freshly reopened decoder.
    skip_frames: usize,
    /// Residual decoded packet kept from `open_next` when leading silence was trimmed without reopening.
    lead: Vec<f32>,
    /// True when `open_next` already reached EOF immediately after `lead`.
    lead_eof: bool,
    /// Active Automix incoming stretch deck, drained verbatim once handed back.
    deck: Option<Box<IncomingDeck>>,
    /// Cache key for looking up and saving Automix analyses.
    cache_key: Option<AutomixKey>,
    /// Frames decoded from song frame 0 (for `TailAnalysis::end`), cleared on seek.
    decoded_frames: Option<u64>,
}

impl Track {
    fn native_rate(&self) -> u32 {
        self.decoder.rate
    }

    fn output_rate(&self) -> u32 {
        self.resampler
            .as_ref()
            .map_or(self.decoder.rate, |r| r.target)
    }

    fn format_info(&self) -> TrackFormat {
        TrackFormat::from_decoded(
            self.item_id,
            &self.decoder,
            &self.download,
            self.from_copy,
            self.loudness_gain,
        )
    }

    /// Forgets what decoding carried from before a decoder seek.
    fn rewind(&mut self) {
        if let Some(resampler) = &mut self.resampler {
            resampler.reset();
        }
        self.finished = false;
        self.lead_trim = None;
        self.all_silent = false;
        self.trimmed = false;
        self.skip_frames = 0;
        self.lead = Vec::new();
        self.lead_eof = false;
        self.deck = None;
        self.decoded_frames = None;
    }

    /// Seeks the decoder to exactly `secs`, for the loop's seamless cuts.
    fn seek_exact(&mut self, secs: f64) -> Result<f64, String> {
        let reached = self.decoder.seek(secs)?;
        self.rewind();
        // A coarse seek lands early, so drop the frames up to `secs`.
        self.skip_frames = ((secs - reached).max(0.0) * f64::from(self.native_rate()) / self.speed)
            .round() as usize;
        Ok(secs.max(reached))
    }

    fn leave_deck(&mut self) {
        if let Some(deck) = &mut self.deck {
            deck.leave();
        }
    }

    // Pulls raw unstretched samples from `decoder`, draining any `lead` packet or skipping trimmed leading frames.
    fn pull_raw(&mut self, out: &mut Vec<f32>) -> Result<Decoded, String> {
        let channels = self.decoder.channels.max(1);
        if !self.lead.is_empty() || self.lead_eof {
            let before = out.len();
            out.extend_from_slice(&self.lead);
            self.lead = Vec::new();
            if let Some(n) = &mut self.decoded_frames {
                *n += ((out.len() - before) / channels) as u64;
            }
            return if std::mem::take(&mut self.lead_eof) {
                Ok(Decoded::EndOfStream)
            } else {
                Ok(Decoded::Samples)
            };
        }
        loop {
            let before = out.len();
            let decoded = self.decoder.decode_next(out)?;
            if self.skip_frames > 0 {
                let produced = (out.len() - before) / channels;
                let drop_frames = produced.min(self.skip_frames);
                if drop_frames > 0 {
                    out.drain(before..before + drop_frames * channels);
                    self.skip_frames -= drop_frames;
                }
                if out.len() == before && !matches!(decoded, Decoded::EndOfStream) {
                    continue;
                }
            }
            if let Some(n) = &mut self.decoded_frames {
                *n += ((out.len() - before) / channels) as u64;
            }
            return Ok(decoded);
        }
    }

    /// Pulls samples at `output_rate()`, resampling lazily when cross-rate matched.
    fn pull_resampled(
        &mut self,
        out: &mut Vec<f32>,
        raw_buf: &mut Vec<f32>,
    ) -> Result<Decoded, String> {
        if self.resampler.is_none() {
            return self.pull_raw(out);
        }
        let before = out.len();
        loop {
            raw_buf.clear();
            let decoded = self.pull_raw(raw_buf)?;
            let resampler = self.resampler.as_mut().unwrap();
            if !raw_buf.is_empty() {
                resampler.process(raw_buf, out);
            }
            if matches!(decoded, Decoded::EndOfStream) {
                resampler.flush(out);
                return Ok(Decoded::EndOfStream);
            }
            if out.len() > before {
                return Ok(Decoded::Samples);
            }
        }
    }

    /// Pulls the next samples at `output_rate()`, passing through any active incoming `Stretch` deck.
    fn next_samples(
        &mut self,
        out: &mut Vec<f32>,
        max_frames: Option<usize>,
        raw_buf: &mut Vec<f32>,
        resample_buf: &mut Vec<f32>,
    ) -> Result<Decoded, String> {
        let channels = self.decoder.channels.max(1);
        let Some(mut deck) = self.deck.take() else {
            return self.pull_resampled(out, raw_buf);
        };
        deck.try_hand_back();
        while deck.render() == 0 {
            if deck.finished() {
                // Drained verbatim or played out; continue seamlessly from the resampled or raw source.
                return self.pull_resampled(out, raw_buf);
            }
            resample_buf.clear();
            let decoded = self.pull_resampled(resample_buf, raw_buf)?;
            if !resample_buf.is_empty() {
                deck.append(resample_buf, channels);
            }
            if matches!(decoded, Decoded::EndOfStream) {
                deck.end_input();
            }
        }
        let avail = deck.available();
        let take = max_frames.map_or(avail, |cap| avail.min(cap));
        deck.take(out, take, channels);
        deck.try_hand_back();
        self.deck = Some(deck);
        Ok(Decoded::Samples)
    }
}

/// A skip's fade, as the device plays it out.
#[derive(Clone, Copy)]
enum Skip {
    /// With nothing decoding, for the next load to start under.
    Fading,
    /// Waiting for the loaded track's first samples, which take its start
    /// and loudness as they join the fade.
    Into(f64, f32),
}

pub(super) struct Engine {
    rx: Receiver<Command>,
    shared: Arc<Shared>,
    on_event: Box<dyn Fn(PlayerEvent) + Send>,
    stream: Option<(cpal::Stream, u32, usize)>,
    playing_on: Option<cpal::DeviceId>,
    track: Option<Track>,
    next: Option<Next>,
    previous: Option<Track>,
    held: HeldPcm,
    fade: Option<Fade>,
    blend: u64,
    skip: Option<Skip>,
    scratch: Vec<f32>,
    raw_scratch: Vec<f32>,
    resample_scratch: Vec<f32>,
    pause_at: Option<Instant>,
    prepare_until: Option<Instant>,
    close_stream_at: Option<Instant>,
    beat_model_unload_at: Option<Instant>,
    vocal_model_unload_at: Option<Instant>,
    fallback_since: Option<Instant>,
    chosen_since: Option<Instant>,
    chosen_failures: u32,
    retry_at: Option<Instant>,
    no_device_reported: bool,
    paused: bool,
    started_at: Option<Instant>,
    retiring: bool,
    speed: f64,
    skip_silence: bool,
    /// Optional neural beat tracker for seeding Automix beat grids.
    beat_tracker: Option<Arc<dyn BeatTracking>>,
    /// Optional neural vocal tracker for Automix vocal boundaries and cues.
    vocal_reader: Option<Arc<SingingReader>>,
    /// Optional persistent store for cached Automix analyses.
    automix_store: Option<Arc<dyn AutomixStore>>,
    /// Active Automix plan awaiting blend start (for live replanning) or in-flight beat tasks.
    planned_automix: Option<PlannedAutomix>,
    /// The A-B loop's start and end in song seconds; it holds off moving on to the next track.
    ab_loop: Option<(f64, f64)>,
    /// The audio past the loop's end, faded out under its start once that's queued.
    loop_tail: Vec<f32>,
}

impl Engine {
    pub(super) fn new(
        rx: Receiver<Command>,
        shared: Arc<Shared>,
        on_event: Box<dyn Fn(PlayerEvent) + Send>,
    ) -> Self {
        Self {
            rx,
            shared,
            on_event,
            stream: None,
            playing_on: None,
            track: None,
            next: None,
            previous: None,
            held: HeldPcm::new(),
            fade: None,
            blend: 0,
            skip: None,
            scratch: Vec::new(),
            raw_scratch: Vec::new(),
            resample_scratch: Vec::new(),
            pause_at: None,
            prepare_until: None,
            close_stream_at: None,
            beat_model_unload_at: None,
            vocal_model_unload_at: None,
            fallback_since: None,
            chosen_since: None,
            chosen_failures: 0,
            retry_at: None,
            no_device_reported: false,
            paused: false,
            started_at: None,
            retiring: false,
            speed: 1.0,
            skip_silence: false,
            beat_tracker: None,
            vocal_reader: None,
            automix_store: None,
            planned_automix: None,
            ab_loop: None,
            loop_tail: Vec::new(),
        }
    }

    pub(super) fn run(mut self) {
        let mut settled = false;
        loop {
            let mut budget = self.decode_budget();
            let command = if budget > 0 {
                match self.rx.try_recv() {
                    Ok(command) => Some(command),
                    Err(mpsc::TryRecvError::Empty) => None,
                    Err(mpsc::TryRecvError::Disconnected) => return,
                }
            } else if settled && self.idle() {
                match self.rx.recv() {
                    Ok(command) => Some(command),
                    Err(_) => return,
                }
            } else {
                // Unsettled, the next pass settles at once, so a burst's end sleeps the long wait.
                let wait = if settled {
                    self.poll_wait()
                } else {
                    Duration::ZERO
                };
                match self.rx.recv_timeout(wait) {
                    Ok(command) => Some(command),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            };
            settled = false;
            self.reopen_lost_device();
            match command {
                Some(Command::Load(opening, download, cache_key)) => {
                    self.load(opening, download, cache_key)
                }
                Some(Command::Queue(opening, download, transition, sung, cache_key)) => {
                    self.queue(opening, download, transition, sung, cache_key)
                }
                Some(Command::ClearNext) => self.drop_next(),
                Some(Command::Seek(secs)) => self.seek(secs),
                Some(Command::Loop(span)) => self.set_loop(span),
                Some(Command::Stop) => self.clear(),
                Some(Command::Skip) => self.fade_out(),
                Some(Command::Pause) => self.apply_paused(),
                Some(Command::Reopen) => {
                    self.chosen_since = None;
                    self.chosen_failures = 0;
                    self.started_at = None;
                    self.retry_at = None;
                    self.no_device_reported = false;
                    if self.stream.is_some()
                        || (self.track.is_some() && !self.shared.paused.load(Ordering::Relaxed))
                    {
                        self.shared.device_lost.store(true, Ordering::Relaxed);
                        self.reopen_lost_device();
                    } else {
                        self.shared.device_lost.store(false, Ordering::Relaxed);
                    }
                }
                Some(Command::Speed(speed)) => self.set_speed(speed),
                Some(Command::SkipSilence(on)) => self.set_skip_silence(on),
                Some(Command::Prepare) => self.prepare(),
                Some(Command::Retire) => self.retiring = true,
                Some(Command::BeatTracker(tracker)) => self.set_beat_tracker(tracker),
                Some(Command::VocalTracker(tracker)) => self.set_vocal_tracker(tracker),
                Some(Command::AutomixStore(store)) => self.automix_store = store,
                Some(Command::UpdateNextSung(sung)) => self.update_next_sung(sung),
                Some(Command::ReplanAutomix) => self.replan_automix(),
                Some(Command::TrimIdle) => self.trim_idle(),
                // `reopen_lost_device` above already handled it.
                Some(Command::Wake) => {}
                None => {
                    self.expire_prepared();
                    self.recheck_device();
                    self.pause_when_due();
                    self.close_idle_stream_if_due();
                    self.expire_beat_model();
                    self.expire_vocal_model();
                    let had_hold = self.hold() > 0;
                    self.poll_next();
                    self.poll_beats();
                    self.check_advanced();
                    self.keep_loop();
                    self.try_switch();
                    self.spill();
                    if self.retiring {
                        let mut output = self.shared.output.lock().unwrap();
                        let retired = output.reverb.retire();
                        self.retiring = output.reverb.retiring();
                        drop(output);
                        drop(retired);
                    }
                    if budget == 0
                        || had_hold
                        || !self.held.is_empty()
                        || self.hold() > 0
                        || self.ab_loop.is_some()
                        || self.previous.is_some()
                    {
                        budget = self.decode_budget();
                    }
                    if budget > 0 {
                        self.decode_some_with_budget(budget);
                    } else {
                        self.check_finished();
                        settled = true;
                    }
                }
            }
        }
    }

    fn beats_pending(&self) -> bool {
        self.planned_automix
            .as_ref()
            .is_some_and(PlannedAutomix::beats_pending)
            || self.next.as_ref().is_some_and(Next::beats_pending)
    }

    fn vocals_pending(&self) -> bool {
        self.planned_automix
            .as_ref()
            .is_some_and(PlannedAutomix::vocals_pending)
            || self.next.as_ref().is_some_and(Next::vocals_pending)
    }

    pub(super) fn sync_download_paused(&self, paused: bool) {
        if let Some(track) = &self.track {
            track.download.set_paused(paused);
        }
        if let Some(next) = &self.next {
            next.download.set_paused(paused);
        }
        if let Some(prev) = &self.previous {
            prev.download.set_paused(paused);
        }
    }

    fn idle(&self) -> bool {
        let stopped = self.track.is_none() && self.previous.is_none();
        let retiring = self.retiring && self.stream.is_some();
        let retry_pending = self.retry_at.is_some() && self.stream.is_none();
        self.pause_at.is_none()
            && self.prepare_until.is_none()
            && self.close_stream_at.is_none()
            && self.beat_model_unload_at.is_none()
            && self.vocal_model_unload_at.is_none()
            && !retry_pending
            && !retiring
            && (stopped || self.shared.paused.load(Ordering::Relaxed))
    }

    fn poll_wait(&self) -> Duration {
        let retiring = self.retiring && self.stream.is_some();
        if self.pause_at.is_some() || retiring {
            return IDLE_POLL;
        }
        let now = Instant::now();
        let mut earliest: Option<Instant> = None;
        let mut consider = |at: Option<Instant>| {
            if let Some(at) = at {
                earliest = Some(earliest.map_or(at, |e| e.min(at)));
            }
        };
        if self.stream.is_none() {
            consider(self.retry_at);
        }
        if self.track.is_none() && self.previous.is_none() {
            consider(self.prepare_until);
        }
        if self.stream.is_some() {
            consider(self.close_stream_at);
        }
        if self.beat_tracker.is_some() {
            consider(self.beat_model_unload_at);
        }
        if self.vocal_reader.is_some() {
            consider(self.vocal_model_unload_at);
        }
        if let Some(at) = earliest {
            let wait = at.saturating_duration_since(now);
            let stopped = self.track.is_none() && self.previous.is_none();
            if stopped || self.shared.paused.load(Ordering::Relaxed) {
                return wait;
            }
            return wait.min(self.playing_wait());
        }
        self.playing_wait()
    }

    /// While a track just plays on (or awaits a planned Automix switch before the blend starts),
    /// sleeps until the queue nears refill or the switch point rather than waking every 20 ms.
    fn playing_wait(&self) -> Duration {
        let active_track = self.track.as_ref().is_some_and(|t| !t.finished)
            && self.skip.is_none()
            && !self.shared.device_lost.load(Ordering::Relaxed);
        let fade_active = self.fade.as_ref().is_some_and(Fade::is_active);
        let pre_blend_automix = active_track && self.planned_automix.is_some() && !fade_active;
        let steady = active_track
            && self.previous.is_none()
            && self.fade.is_none()
            && self.planned_automix.is_none()
            && self.blend == 0;
        if !steady && !pre_blend_automix {
            return IDLE_POLL;
        }
        let output = self
            .shared
            .output
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let per_sec = f64::from(output.rate) * output.channels as f64;
        if per_sec == 0.0 || output.advanced || (steady && output.switch_at.is_some()) {
            return IDLE_POLL;
        }
        let ahead = output.samples.len() as f64 / per_sec;
        // Up as a loop's jump is heard, to place the next one in time.
        let jump = output.loop_back.map_or(f64::MAX, |(at, _)| {
            at.saturating_sub(output.frames_played) as f64 / f64::from(output.rate)
        });
        let until_switch = output.switch_at.map_or(f64::MAX, |at| {
            at.saturating_sub(output.frames_played) as f64 / f64::from(output.rate)
        });
        let floor = if pre_blend_automix && self.held.is_empty() {
            gapless::LOW_WATER_SECS
        } else {
            REFILL_SECS
        };
        Duration::from_secs_f64(
            (ahead - floor)
                .min(jump)
                .min(until_switch)
                .clamp(0.0, BUFFER_AHEAD_SECS),
        )
        .max(IDLE_POLL)
    }

    fn set_loaded(&self, loaded: bool) {
        let mut output = self
            .shared
            .output
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        output.loaded = loaded;
        if !loaded {
            output.underrun = false;
        }
    }

    /// Call after any change to `track`, `previous` or `next`.
    pub(super) fn sync_formats(&self) {
        let producing = self.track.as_ref().map(Track::format_info);
        let heard = self.previous.as_ref().map(Track::format_info).or(producing);
        let next = self
            .next
            .as_ref()
            .and_then(|n| n.ready.as_ref().map(|o| n.format_info(o)));
        let mut slots = self
            .shared
            .formats
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        slots.heard = heard;
        slots.producing = producing;
        slots.next = next;
    }

    pub(super) fn drop_stream(&mut self) {
        self.stream = None;
        self.shared.device_output_rate.store(0, Ordering::Relaxed);
    }

    // Closes the WASAPI stream and drops reverb delay lines outside the output lock.
    pub(super) fn close_stream(&mut self) {
        self.close_stream_at = None;
        self.prepare_until = None;
        self.pause_at = None;
        self.drop_stream();
        self.playing_on = None;
        self.started_at = None;
        self.fallback_since = None;
        self.chosen_since = None;
        self.retiring = false;
        self.shared.device_lost.store(false, Ordering::Relaxed);
        let freed = {
            let mut output = self
                .shared
                .output
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            output.underrun = false;
            output.gain = 0.0;
            output.reverb.release()
        };
        drop(freed);
        self.free_scratch();
    }

    fn arm_stop_stream_close(&mut self) {
        if self.stream.is_some() && self.track.is_none() && self.previous.is_none() {
            // Drain quickly when nothing is queued or ringing in reverb.
            // Only ask: `close` would ramp the reverb out before its tail rings.
            let draining = {
                let output = self
                    .shared
                    .output
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                !output.samples.is_empty() || !output.reverb.dry()
            };
            let delay = if draining {
                STOP_CLOSE_AFTER
            } else {
                STOP_CLOSE_QUICK
            };
            self.close_stream_at = Some(Instant::now() + delay);
        }
    }

    fn close_idle_stream_if_due(&mut self) {
        let Some(at) = self.close_stream_at else {
            return;
        };
        let stopped = self.track.is_none() && self.previous.is_none();
        let paused = self.shared.paused.load(Ordering::Relaxed);
        if (!stopped && !paused) || self.stream.is_none() {
            self.close_stream_at = None;
            return;
        }
        if Instant::now() < at {
            return;
        }
        if stopped && !paused {
            let mut output = self
                .shared
                .output
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !output.samples.is_empty() || !output.reverb.close() {
                self.close_stream_at = Some(Instant::now() + IDLE_POLL);
                return;
            }
        }
        self.close_stream();
        if stopped {
            let freed = {
                let mut output = self
                    .shared
                    .output
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                output.take_samples()
            };
            drop(freed);
        }
    }

    pub(super) fn unload_beat_model(&mut self) {
        self.beat_model_unload_at = None;
        if let Some(tracker) = &self.beat_tracker {
            tracker.unload();
        }
    }

    pub(super) fn note_beat_ask_started(&mut self) {
        self.beat_model_unload_at = None;
    }

    pub(super) fn note_beat_ask_finished(&mut self) {
        if self.beat_tracker.is_some() && !self.beats_pending() {
            self.beat_model_unload_at = Some(Instant::now() + BEAT_MODEL_IDLE);
        }
    }

    fn expire_beat_model(&mut self) {
        let Some(at) = self.beat_model_unload_at else {
            return;
        };
        if self.beats_pending() {
            self.beat_model_unload_at = None;
            return;
        }
        let now = Instant::now();
        if now >= at {
            self.beat_model_unload_at = self
                .beat_tracker
                .as_ref()
                .and_then(|tracker| tracker.unload_if_idle(now, BEAT_MODEL_IDLE))
                .map(|rem| now + rem);
        }
    }

    pub(super) fn unload_vocal_model(&mut self) {
        self.vocal_model_unload_at = None;
        if let Some(reader) = &self.vocal_reader {
            reader.unload();
        }
    }

    pub(super) fn note_vocal_ask_started(&mut self) {
        self.vocal_model_unload_at = None;
    }

    pub(super) fn note_vocal_ask_finished(&mut self) {
        if self.vocal_reader.is_some() && !self.vocals_pending() {
            self.vocal_model_unload_at = Some(Instant::now() + VOCAL_MODEL_IDLE);
        }
    }

    fn expire_vocal_model(&mut self) {
        let Some(at) = self.vocal_model_unload_at else {
            return;
        };
        if self.vocals_pending() {
            self.vocal_model_unload_at = None;
            return;
        }
        let now = Instant::now();
        if now >= at {
            self.vocal_model_unload_at = self
                .vocal_reader
                .as_ref()
                .and_then(|reader| reader.unload_if_idle(now, VOCAL_MODEL_IDLE, VOCAL_MODEL_IDLE))
                .map(|rem| now + rem);
        }
    }

    fn free_scratch(&mut self) {
        self.scratch = Vec::new();
        self.raw_scratch = Vec::new();
        self.resample_scratch = Vec::new();
    }

    fn trim_idle(&mut self) {
        if !self.beats_pending() {
            self.unload_beat_model();
        }
        if !self.vocals_pending() {
            self.unload_vocal_model();
        }
        let stopped = self.track.is_none() && self.previous.is_none();
        let paused = self.shared.paused.load(Ordering::Relaxed);
        if stopped || paused {
            if self.stream.is_some() {
                self.close_stream();
            }
            self.free_scratch();
            if self.held.is_empty() {
                self.held.clear();
            }
            if stopped {
                let freed = {
                    let mut output = self
                        .shared
                        .output
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    output.take_samples()
                };
                drop(freed);
            }
        }
    }

    fn expire_prepared(&mut self) {
        let Some(at) = self.prepare_until else {
            return;
        };
        if self.track.is_some() {
            self.prepare_until = None;
            return;
        }
        if Instant::now() >= at {
            self.close_stream();
        }
    }

    fn clear(&mut self) {
        let had_beats = self.beats_pending();
        let had_vocals = self.vocals_pending();
        self.prepare_until = None;
        self.drop_tracks();
        // Swap out the output sample buffer under lock and free its heap allocation outside.
        let freed = {
            let mut output = self
                .shared
                .output
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            output.reset(0.0);
            output.take_samples()
        };
        drop(freed);
        self.unload_beat_model();
        if had_beats && self.beat_tracker.is_some() {
            self.beat_model_unload_at = Some(Instant::now() + BEAT_MODEL_IDLE);
        }
        self.unload_vocal_model();
        if had_vocals && self.vocal_reader.is_some() {
            self.vocal_model_unload_at = Some(Instant::now() + VOCAL_MODEL_IDLE);
        }
        self.arm_stop_stream_close();
    }

    fn drop_tracks(&mut self) {
        self.track = None;
        self.next = None;
        self.previous = None;
        self.held.clear();
        self.fade = None;
        self.blend = 0;
        self.skip = None;
        self.planned_automix = None;
        self.ab_loop = None;
        self.retry_at = None;
        self.no_device_reported = false;
        self.free_scratch();
        self.set_loaded(false);
        self.sync_formats();
        if self.stream.is_none() {
            self.shared.device_lost.store(false, Ordering::Relaxed);
        }
    }

    fn decode_budget(&self) -> usize {
        let Some(track) = &self.track else {
            return 0;
        };
        if track.finished {
            return 0;
        }
        let output = self
            .shared
            .output
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let rate = track.output_rate().max(1);
        let channels = track.decoder.channels.max(1);
        let ahead = output.samples.len() as f64 / (rate as usize * channels) as f64;
        // While a jump is unheard, decoding past the loop's end would only be cut again.
        if let Some((_, end)) = self.ab_loop
            && output.loop_back.is_some()
        {
            let queued = (output.samples.len() + self.held.len()) / channels;
            if output.position_at(output.frames_played + queued as u64) >= end {
                return 0;
            }
        }
        // Leave incoming untouched while pre-blend outgoing audio keeps output topped up,
        // so late beat-model answers or sung spans can still replan cleanly.
        if self.previous.is_some()
            && self.planned_automix.as_ref().is_some_and(|p| p.can_replan)
            && output.switch_at.is_some_and(|at| {
                let queued = output.frames_played + (output.samples.len() / channels) as u64;
                queued < at
            })
            && ahead >= gapless::LOW_WATER_SECS
        {
            return 0;
        }
        let hold = self.hold();
        if ahead < BUFFER_AHEAD_SECS || self.held.len() < hold {
            let target_out = gapless::samples_in(BUFFER_AHEAD_SECS, rate, 1);
            let need_out = target_out.saturating_sub(output.samples.len() / channels);
            let need_hold = hold.saturating_sub(self.held.len()) / channels;
            need_out.max(need_hold).max(1)
        } else {
            0
        }
    }

    #[cfg(test)]
    fn wants_samples(&self) -> bool {
        self.decode_budget() > 0
    }

    fn load(&mut self, opening: Opening, download: Arc<Download>, cache_key: Option<AutomixKey>) {
        let mut decoder = match Decoder::open(download.reader(), &opening.mime) {
            Ok(decoder) => decoder,
            Err(e) => {
                self.clear();
                if !self.is_current(&download) {
                    return;
                }
                (self.on_event)(failed(&download, e));
                return;
            }
        };
        let (rate, channels) = (decoder.rate, decoder.channels);
        log::debug!("playing {} at {rate} Hz, {channels} ch", opening.mime);
        let mut start = 0.0;
        if opening.start_at > 0.0 {
            match decoder.seek(opening.start_at) {
                Ok(reached) => start = reached,
                Err(e) => log::warn!("could not resume at {:.0} s: {e}", opening.start_at),
            }
        }
        self.begin(decoder, Arc::clone(&download), &opening, start, cache_key);
        self.open_stream_or_wait(rate, channels);
    }

    fn prepare(&mut self) {
        if self.track.is_some() || self.shared.paused.load(Ordering::Relaxed) {
            return;
        }
        self.close_stream_at = None;
        if self.stream.is_some() {
            if self.prepare_until.is_some() {
                self.prepare_until = Some(Instant::now() + PREPARE_IDLE);
            }
            return;
        }
        match self.ensure_stream(48_000, 2) {
            Ok(()) => self.prepare_until = Some(Instant::now() + PREPARE_IDLE),
            Err(e) => log::debug!("could not prepare audio output: {e}"),
        }
    }

    fn set_skip_silence(&mut self, on: bool) {
        if self.skip_silence == on {
            return;
        }
        self.skip_silence = on;
        if !on {
            if let Some(track) = &mut self.track
                && let Some(lt) = track.lead_trim.take()
            {
                let skipped_secs = lt.skipped as f64 * track.speed / f64::from(track.output_rate());
                if let Some(Skip::Into(start, _)) = &mut self.skip {
                    *start += skipped_secs;
                } else {
                    self.shared
                        .output
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .base_secs += skipped_secs;
                }
            }
            self.spill();
        }
    }

    fn begin(
        &mut self,
        mut decoder: Decoder,
        download: Arc<Download>,
        opening: &Opening,
        start: f64,
        cache_key: Option<AutomixKey>,
    ) {
        let loudness = loudness_gain(opening.loudness_db);
        let trim_lead = opening.start_at == 0.0;
        self.prepare_until = None;
        self.close_stream_at = None;
        decoder.set_speed(self.speed);
        let lead_trim =
            (self.skip_silence && trim_lead).then(|| LeadTrim::new(self.speed, decoder.rate));
        let under = matches!(self.skip, Some(Skip::Fading))
            && gapless::same_format(
                &decoder,
                &self
                    .shared
                    .output
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner),
            );
        self.drop_tracks();
        {
            let mut output = self
                .shared
                .output
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            output.speed = self.speed;
            output.loaded = true;
            if !under {
                output.reset(start);
            }
        }
        if under {
            self.skip = Some(Skip::Into(start, loudness));
        } else {
            self.shared.set_loudness(loudness);
        }
        self.track = Some(Track {
            decoder,
            download,
            item_id: opening.item_id,
            from_copy: opening.from_copy,
            loudness_gain: loudness,
            resampler: None,
            finished: false,
            started: false,
            lead_trim,
            speed: self.speed,
            all_silent: false,
            trimmed: false,
            spilled: false,
            skip_frames: 0,
            lead: Vec::new(),
            lead_eof: false,
            deck: None,
            cache_key,
            decoded_frames: trim_lead.then_some(0),
        });
        self.sync_formats();
    }

    fn is_current(&self, download: &Arc<Download>) -> bool {
        self.shared
            .download
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|d| Arc::ptr_eq(d, download))
    }

    fn seek(&mut self, secs: f64) {
        if self.undo_switch() {
            self.sync_formats();
            (self.on_event)(PlayerEvent::NextDropped);
        }
        let Some(track) = &mut self.track else {
            return;
        };
        match track.decoder.seek(secs) {
            Ok(reached) => {
                track.rewind();
                track.spilled = false;
                self.held.clear();
                self.fade = None;
                self.blend = 0;
                let had_beats = self
                    .planned_automix
                    .as_ref()
                    .is_some_and(PlannedAutomix::beats_pending);
                self.planned_automix = None;
                if let Some(Skip::Into(_, loudness)) = self.skip.take() {
                    self.shared.set_loudness(loudness);
                }
                let mut output = self.shared.output.lock().unwrap();
                let respeed = output.speed != self.speed;
                if respeed {
                    output.speed = self.speed;
                    track.decoder.set_speed(self.speed);
                    track.speed = self.speed;
                }
                // What's playing fades out under the new spot rather than cutting off mid-wave.
                let paused = self.shared.paused.load(Ordering::Relaxed);
                if !paused && gapless::fade_queue(&mut output, gapless::SEEK_FADE_SECS, reached) {
                    output.reverb.closing = false;
                    let loudness =
                        f32::from_bits(self.shared.loudness_gain.load(Ordering::Relaxed));
                    self.skip = Some(Skip::Into(reached, loudness));
                } else {
                    output.reset(reached);
                }
                drop(output);
                let next_dropped = respeed && self.next.take().is_some();
                if had_beats || next_dropped {
                    self.note_beat_ask_finished();
                }
                if next_dropped {
                    self.sync_formats();
                    (self.on_event)(PlayerEvent::NextDropped);
                }
            }
            Err(e) => log::warn!("{e}"),
        }
    }

    fn set_loop(&mut self, span: Option<(f64, f64)>) {
        self.ab_loop = span;
        // A jump still queued was for the old span, so take it back and play on from its cut.
        let cut = {
            let mut output = self.shared.output.lock().unwrap();
            output.loop_back.take().map(|(at, _)| {
                let keep = at.saturating_sub(output.frames_played) as usize * output.channels;
                gapless::keep_queued(&mut self.held, &mut output.samples, keep);
                output.position_at(at)
            })
        };
        if let Some(at) = cut {
            let exact = self.track.as_mut().map_or(Ok(at), |t| t.seek_exact(at));
            if let Err(e) = exact {
                log::warn!("{e}");
                self.seek(at);
            }
        } else if span.is_some() && self.undo_switch() {
            // The loop is on the song being heard, so an unheard switch goes back.
            self.sync_formats();
            (self.on_event)(PlayerEvent::NextDropped);
        }
        self.keep_loop();
    }

    /// Once the loop's end is queued, cuts there and carries on from its start, under a
    /// fade from what followed the end. Waits for the last jump to be heard first.
    fn keep_loop(&mut self) {
        let Some((start, end)) = self.ab_loop else {
            return;
        };
        if self.previous.is_some() || self.fade.is_some() || self.skip.is_some() {
            return;
        }
        let Some(track) = &mut self.track else {
            return;
        };
        let (cut, channels, fade) = {
            let mut output = self
                .shared
                .output
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let channels = output.channels.max(1);
            if let Some((at, _)) = output.loop_back {
                let from = at.saturating_sub(output.frames_played) as usize * channels;
                gapless::fade_under(&mut output.samples, from, &mut self.loop_tail, channels);
                return;
            }
            if output.switch_at.is_some() || output.rate == 0 {
                return;
            }
            let in_queue = (output.samples.len() / channels) as u64;
            let queued = in_queue + (self.held.len() / channels) as u64;
            let fade = gapless::samples_in(gapless::SEEK_FADE_SECS, output.rate, 1) as u64;
            let per_sec = f64::from(output.rate) / output.speed;
            // Frames from the playhead to the end, none if it's already past.
            let to_end = ((end - output.position()) * per_sec).round().max(0.0) as u64;
            // Waits for the end plus the fade to be decoded, or the song's end, and all of
            // that to be in the device queue.
            let past = (to_end + fade).min(queued);
            if (to_end + fade > queued && !track.finished) || past > in_queue {
                return;
            }
            (
                output.frames_played + to_end.min(queued),
                channels,
                fade as usize,
            )
        };
        // Off the lock, so the device plays on while the decoder seeks and this allocates.
        self.loop_tail.reserve(fade * channels);
        let start = match track.seek_exact(start) {
            Ok(start) => start,
            Err(e) => {
                log::warn!("could not loop: {e}");
                self.ab_loop = None;
                (self.on_event)(PlayerEvent::LoopDropped);
                return;
            }
        };
        let mut output = self
            .shared
            .output
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let keep = cut.saturating_sub(output.frames_played);
        let from = (keep as usize * channels).min(output.samples.len());
        let until = (from + fade * channels).min(output.samples.len());
        self.loop_tail.clear();
        self.loop_tail.extend(output.samples.range(from..until));
        // Short of the song's end, silence, so the start still fades in.
        self.loop_tail.resize(fade * channels, 0.0);
        gapless::keep_queued(
            &mut self.held,
            &mut output.samples,
            keep as usize * channels,
        );
        output.loop_back = Some((output.frames_played + keep, start));
    }

    fn set_speed(&mut self, speed: f64) {
        self.speed = speed;
        {
            let output = self.shared.output.lock().unwrap();
            let blending = output.switch_at.is_none() && output.frames_played < self.blend;
            if output.speed == speed || blending {
                return;
            }
        }
        let had_beats = self.beats_pending()
            || self
                .next
                .as_ref()
                .is_some_and(|n| n.is_automix && n.ready.is_none());
        let undone = self.undo_switch();
        let next_dropped = self.next.take().is_some();
        if next_dropped || undone {
            self.sync_formats();
        }
        if had_beats {
            self.note_beat_ask_finished();
        }
        if next_dropped || undone {
            (self.on_event)(PlayerEvent::NextDropped);
        }
        let position = self.shared.output.lock().unwrap().position();
        match (&mut self.track, &mut self.skip) {
            (Some(track), Some(Skip::Into(start, _))) => match track.decoder.seek(*start) {
                Ok(reached) => {
                    let trimming = track.lead_trim.is_some();
                    track.rewind();
                    *start = reached;
                    track.lead_trim = trimming.then(|| LeadTrim::new(speed, track.output_rate()));
                    track.spilled = false;
                    track.decoder.set_speed(speed);
                    track.speed = speed;
                    self.shared.output.lock().unwrap().speed = speed;
                }
                Err(e) => log::warn!("{e}"),
            },
            (Some(_), _) => self.seek(position),
            (None, _) => self.shared.output.lock().unwrap().speed = speed,
        }
    }

    #[cfg(test)]
    fn decode_some(&mut self) {
        let budget = self.decode_budget().max(1);
        self.decode_some_with_budget(budget);
    }

    fn decode_some_with_budget(&mut self, budget: usize) {
        let Some(track) = &mut self.track else {
            return;
        };
        let mut scratch = std::mem::take(&mut self.scratch);
        let mut raw_scratch = std::mem::take(&mut self.raw_scratch);
        let mut resample_scratch = std::mem::take(&mut self.resample_scratch);
        scratch.clear();
        let channels = track.decoder.channels.max(1);
        // Cap deck reads to the blend end so the incoming deck hands back right on the boundary.
        let fade_cap = track
            .deck
            .as_ref()
            .and_then(|_| self.fade.as_ref().map(Fade::remaining_frames))
            .filter(|&rem| rem > 0);
        let pre_blend_replan =
            self.previous.is_some() && self.planned_automix.as_ref().is_some_and(|p| p.can_replan);
        let can_batch = track.lead_trim.is_none()
            && track.deck.is_none()
            && self.fade.is_none()
            && self.skip.is_none()
            && self.ab_loop.is_none()
            && !pre_blend_replan;
        let batch_limit = budget.min(DECODE_BATCH_FRAMES);
        let decoded = loop {
            let before = scratch.len();
            let call_max = fade_cap.map(|cap| cap.saturating_sub(before / channels));
            if call_max == Some(0) {
                break Ok(Decoded::Samples);
            }
            match track.next_samples(
                &mut scratch,
                call_max,
                &mut raw_scratch,
                &mut resample_scratch,
            ) {
                Ok(Decoded::Samples) => {
                    if !can_batch
                        || scratch.len() == before
                        || scratch.len() / channels >= batch_limit
                    {
                        break Ok(Decoded::Samples);
                    }
                }
                other => break other,
            }
        };
        match decoded {
            Ok(decoded) => {
                let mut ended = matches!(decoded, Decoded::EndOfStream);
                let mut rewound = false;
                if let Some(lt) = &mut track.lead_trim {
                    if !scratch.is_empty() {
                        lt.saw_samples = true;
                    }
                    let silent = scratch
                        .chunks_exact(channels)
                        .take(lt.limit - lt.skipped)
                        .take_while(|f| gapless::is_silent(f))
                        .count();
                    scratch.drain(..silent * channels);
                    lt.skipped += silent;
                    if !scratch.is_empty() {
                        let skipped_secs =
                            lt.skipped as f64 * track.speed / f64::from(track.output_rate());
                        track.lead_trim = None;
                        if let Some(Skip::Into(start, _)) = &mut self.skip {
                            *start += skipped_secs;
                        } else {
                            self.shared
                                .output
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .base_secs += skipped_secs;
                        }
                    } else if ended {
                        let lt = track.lead_trim.take().unwrap();
                        if lt.saw_samples {
                            track.all_silent = true;
                            if let Ok(reached) = track.decoder.seek(0.0) {
                                if let Some(resampler) = &mut track.resampler {
                                    resampler.reset();
                                }
                                ended = false;
                                rewound = true;
                                track.decoded_frames = Some(0);
                                if let Some(Skip::Into(start, _)) = &mut self.skip {
                                    *start = reached;
                                } else {
                                    self.shared
                                        .output
                                        .lock()
                                        .unwrap_or_else(PoisonError::into_inner)
                                        .base_secs = reached;
                                }
                            } else {
                                let skipped_secs = lt.skipped as f64 * track.speed
                                    / f64::from(track.output_rate());
                                if let Some(Skip::Into(start, _)) = &mut self.skip {
                                    *start += skipped_secs;
                                } else {
                                    self.shared
                                        .output
                                        .lock()
                                        .unwrap_or_else(PoisonError::into_inner)
                                        .base_secs += skipped_secs;
                                }
                                scratch.resize(channels, 0.0);
                            }
                        }
                    }
                }
                if rewound {
                    self.scratch = scratch;
                    if track.resampler.is_some() {
                        self.raw_scratch = raw_scratch;
                    }
                    if track.deck.is_some() {
                        self.resample_scratch = resample_scratch;
                    }
                    return;
                }
                let trim = if ended {
                    track.finished = true;
                    if let Some(remaining) = self.fade.as_ref().map(Fade::remaining) {
                        scratch.resize(scratch.len().max(remaining), 0.0);
                    }
                    (self.skip_silence && !track.all_silent && self.fade.is_none()).then(|| {
                        track.trimmed = true;
                        gapless::samples_in(
                            crate::audio::SILENCE_TRIM_SECS / track.speed,
                            track.output_rate(),
                            channels,
                        )
                    })
                } else {
                    None
                };
                if !scratch.is_empty() {
                    self.push_with_trim(&mut scratch, channels, trim);
                } else if let Some(trim) = trim {
                    self.trim_held_tail(channels, trim);
                    self.spill();
                } else if ended {
                    self.spill();
                }
                let cap = MAX_FRAME * channels;
                if ended {
                    scratch.clear();
                    scratch.shrink_to(cap);
                    raw_scratch.clear();
                    raw_scratch.shrink_to(cap);
                    resample_scratch.clear();
                    resample_scratch.shrink_to(cap);
                } else {
                    let limit = cap * 4;
                    if scratch.capacity() > limit {
                        scratch.clear();
                        scratch.shrink_to(cap * 2);
                    }
                    if raw_scratch.capacity() > limit {
                        raw_scratch.clear();
                        raw_scratch.shrink_to(cap * 2);
                    }
                    if resample_scratch.capacity() > limit {
                        resample_scratch.clear();
                        resample_scratch.shrink_to(cap * 2);
                    }
                }
            }
            Err(e) => {
                track.finished = true;
                let download = Arc::clone(&track.download);
                if self.is_current(&download) {
                    self.track = None;
                    self.set_loaded(false);
                    self.sync_formats();
                    self.arm_stop_stream_close();
                    (self.on_event)(failed(&download, e));
                }
            }
        }
        if let Some(track) = &self.track {
            self.scratch = scratch;
            if track.resampler.is_some() {
                self.raw_scratch = raw_scratch;
            }
            if track.deck.is_some() {
                self.resample_scratch = resample_scratch;
            }
        }
    }

    fn check_finished(&mut self) {
        let Some(track) = &self.track else {
            return;
        };
        if self.next.is_some() {
            return;
        }
        if track.finished
            && self.held.is_empty()
            && self
                .shared
                .output
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .samples
                .is_empty()
        {
            let event = if track.started {
                PlayerEvent::Ended
            } else {
                PlayerEvent::Error("the stream ended before playing".into())
            };
            self.track = None;
            self.set_loaded(false);
            self.sync_formats();
            self.free_scratch();
            self.arm_stop_stream_close();
            (self.on_event)(event);
        }
    }
}

fn failed(download: &Download, error: String) -> PlayerEvent {
    if download.dropped() {
        PlayerEvent::Dropped(error)
    } else {
        PlayerEvent::Error(error)
    }
}
