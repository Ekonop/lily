//! Audio engine: one thread decodes into a sample queue the device drains.
//! The queued track's samples follow in the same queue, mixed over the held
//! tail for a crossfade, and the app hears of the change only once the
//! device callback reaches them.

mod decode;
mod engine;
pub mod eq;
mod limiter;
mod opus;
mod output;
mod reverb;
mod source;
mod stereo;
mod stretch;

use std::{
    fs::File,
    io,
    ops::Range,
    path::PathBuf,
    sync::{
        Arc, Mutex, PoisonError, Weak,
        atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering},
        mpsc::{self, Sender},
    },
    thread,
    time::Instant,
};

#[cfg(test)]
pub use engine::BeatMel;
use engine::Engine;
pub(crate) use engine::has_avx2_fma;
#[cfg(target_arch = "x86_64")]
pub(crate) use engine::hsum_f32x8_avx2;
pub use engine::{AutomixAnalyses, BeatTracking, Seed, VocalTracking, automix_seed};
use output::Output;
pub use output::SLEEP_FADE;
pub use reverb::Reverb;
use source::Download;
#[cfg(test)]
pub(crate) use source::InUse;
pub use source::{
    AudioTransfers, FetchFileError, Refresh, Source, TransferGuard, TransferKey, TransferScope,
    in_use,
};
pub use stereo::Crossfeed;

pub const MIN_SPEED: f32 = 0.5;
pub const MAX_SPEED: f32 = 2.0;

/// The most silence cut from either side of a blend, so a quiet
/// passage or a hidden track is not mistaken for the end.
const SILENCE_TRIM_SECS: f64 = 4.0;

/// How the queued track follows the current one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Transition {
    Gapless,
    /// A fade of this many seconds, along this curve.
    Crossfade(f64, FadeCurve),
    /// A blend planned from both tracks' sound (`engine::automix`).
    Automix,
}

/// How a plain crossfade trades one track's level for the other's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FadeCurve {
    /// Keeps the sum about as loud throughout.
    #[default]
    EqualPower,
    Linear,
    /// Eases in and out, an S-curve.
    Smooth,
}

impl FadeCurve {
    pub fn index(self) -> i32 {
        self as i32
    }

    pub fn from_index(i: i32) -> Self {
        match i {
            1 => Self::Linear,
            2 => Self::Smooth,
            _ => Self::EqualPower,
        }
    }
}

impl Transition {
    /// Extra song seconds queued ahead when a beat model is installed.
    pub const AUTOMIX_BEAT_MODEL_SECS: f64 = engine::AUTOMIX_BEAT_MODEL_SECS;

    /// The current track's end held back from the device for the move, in
    /// song time, so the next track must be queued at least this early.
    pub fn hold_secs(self) -> f64 {
        match self {
            Self::Gapless => 0.0,
            Self::Crossfade(secs, _) => secs + SILENCE_TRIM_SECS,
            Self::Automix => engine::AUTOMIX_TAIL_SECS + SILENCE_TRIM_SECS,
        }
    }

    /// `hold_secs`, adding `AUTOMIX_BEAT_MODEL_SECS` when a beat model is active.
    pub fn hold_secs_for(self, modelling: bool) -> f64 {
        let base = self.hold_secs();
        if self == Self::Automix && modelling {
            base + Self::AUTOMIX_BEAT_MODEL_SECS
        } else {
            base
        }
    }
}

/// Cache identity for an audio file, used to look up and store Automix analyses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomixKey {
    pub key: String,
    pub bytes: u64,
}

/// Shared lookup/save hook connecting the audio engine to `AutomixMemory`.
pub trait AutomixStore: Send + Sync {
    fn get(&self, key: &str, bytes: u64) -> Option<AutomixAnalyses>;
    fn put(&self, key: &str, bytes: u64, analyses: AutomixAnalyses);
}

/// A stream to play: where its bytes come from and what the engine opens
/// them with.
pub struct StreamSpec {
    pub input: Input,
    pub opening: Opening,
}

/// Downloaded stream payload sharing live prefix bytes and redirects with concurrent downloads.
pub struct StreamInput {
    pub source: Source,
    pub refresh: Refresh,
    pub keep: Option<Keep>,
    pub transfer: Option<TransferGuard>,
    pub redirected_url: Option<String>,
}

pub enum Input {
    Stream(Box<StreamInput>),
    File(PathBuf),
}

/// Where a stream is kept once all of it has arrived, and what then runs, on
/// the download's thread.
pub struct Keep {
    pub path: PathBuf,
    /// Handed what writes the whole stream to a file, should it still be wanted.
    pub kept: Box<dyn FnOnce(WriteOut) -> io::Result<()> + Send>,
}

/// Writes the whole stream to a file, a block at a time.
pub type WriteOut<'a> = &'a mut dyn FnMut(&mut File) -> io::Result<()>;

/// What the engine really plays for an item, shown in stats for nerds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlayingFormat {
    pub sample_rate: u32,
    pub channels: usize,
    pub bit_depth: Option<u32>,
    pub file_size: u64,
    pub from_copy: bool,
    pub gain: Option<f32>,
    pub output_rate: Option<u32>,
}

pub struct Opening {
    pub item_id: u64,
    pub from_copy: bool,
    pub mime: String,
    /// Integrated loudness YouTube measured, used to even out volume.
    pub loudness_db: Option<f32>,
    pub start_at: f64,
}

/// Where the two songs of a blend are sung, in song seconds, from their timed
/// lyrics; `None` where unknown. Only Automix reads it.
#[derive(Default, Clone, PartialEq)]
pub struct Sung {
    pub current: Option<Vec<Range<f64>>>,
    pub next: Option<Vec<Range<f64>>>,
    pub current_exact_ends: Option<Vec<bool>>,
}

impl Sung {
    pub fn new(
        current: Option<Vec<Range<f64>>>,
        next: Option<Vec<Range<f64>>>,
        current_exact_ends: Option<Vec<bool>>,
    ) -> Self {
        let current_exact_ends = current
            .as_ref()
            .and_then(|spans| Self::normalised_exact_ends(current_exact_ends, spans.len()));
        Self {
            current,
            next,
            current_exact_ends,
        }
    }

    pub fn normalised_exact_ends(flags: Option<Vec<bool>>, count: usize) -> Option<Vec<bool>> {
        let flags = flags?;
        (flags.len() == count && flags.iter().any(|&exact| exact)).then_some(flags)
    }
}

/// The output devices plugged in, as cpal ID and name, and the default's ID.
/// Slow, and cpal sets up COM on the calling thread, so best called on one of
/// its own.
pub fn output_devices() -> (Vec<(String, String)>, Option<String>) {
    use cpal::traits::{DeviceTrait, HostTrait};
    let host = cpal::default_host();
    let default = (host.default_output_device()).and_then(|d| Some(d.id().ok()?.to_string()));
    let Ok(devices) = host.output_devices() else {
        return (Vec::new(), default);
    };
    let devices = devices
        .filter_map(|d| {
            Some((
                d.id().ok()?.to_string(),
                d.description().ok()?.name().to_owned(),
            ))
        })
        .collect();
    (devices, default)
}

/// Streams the whole download straight into `file` on this thread, borrowing live bytes
/// and redirects from `transfer` when active; fails once `cancel` fires.
pub fn fetch_to_shared(
    source: Source,
    refresh: Refresh,
    file: &mut File,
    cancel: Arc<crate::streams::sabr::Cancel>,
    transfer: Option<TransferGuard>,
    redirected_url: Option<String>,
) -> Result<(), FetchFileError> {
    Download::fetch_to_shared(source, refresh, file, cancel, transfer, redirected_url)
}

#[derive(Debug)]
pub enum PlayerEvent {
    /// The track has started producing sound.
    Started,
    /// The queued track has become audible, with no gap.
    Advanced,
    /// The queued track was dropped, as a seek kept the current one going.
    NextDropped,
    /// The queued track's stream failed to open, so it is not worth
    /// reusing; the track loads afresh once the current one ends. `dropped`
    /// as for `Dropped`.
    NextFailed {
        dropped: bool,
    },
    /// The track played to the end, with nothing queued.
    Ended,
    /// The A-B loop was dropped, as the decoder couldn't seek back to its start.
    LoopDropped,
    Error(String),
    /// The track's download gave up on a connection that stopped answering.
    Dropped(String),
    /// The device playing was unplugged, so the player paused itself.
    Unplugged,
    /// No output device could be opened; the engine is keeping the track and retrying.
    NoDevice,
    /// An output device opened, by its cpal ID.
    Output(String),
}

enum Command {
    Load(Opening, Arc<Download>, Option<AutomixKey>),
    Queue(Opening, Arc<Download>, Transition, Sung, Option<AutomixKey>),
    ClearNext,
    Seek(f64),
    /// Jumps back from the second song time to the first until cleared or the track changes.
    Loop(Option<(f64, f64)>),
    Stop,
    /// Stops with a short fade for the next load to start under.
    Skip,
    /// Pauses or resumes the device to match `Shared::paused`.
    Pause,
    /// Opens the device again, as another was chosen.
    Reopen,
    /// Plays at this speed, keeping the pitch.
    Speed(f64),
    /// Cuts silence before a song starts and after it ends.
    SkipSilence(bool),
    /// Opens a silent output stream early while the first song resolves.
    Prepare,
    /// Frees the reverb's lines once rung out, as it was turned off ringing.
    Retire,
    /// Installs or removes the neural beat tracker for Automix.
    BeatTracker(Option<Arc<dyn BeatTracking>>),
    /// Installs or removes the neural vocal tracker for Automix.
    VocalTracker(Option<Arc<dyn VocalTracking>>),
    /// Installs or removes the Automix analysis cache store.
    AutomixStore(Option<Arc<dyn AutomixStore>>),
    /// Refreshes sung spans so an unstarted Automix blend can replan.
    UpdateNextSung(Sung),
    /// Replans an unstarted Automix blend after normalisation changes gain ratio.
    ReplanAutomix,
    // Drops idle audio device stream, beat model, and scratch buffers when paused or stopped.
    TrimIdle,
    /// Wakes the engine from a long wait to see `Shared::device_lost`.
    Wake,
}

/// Empties a download slot and cancels what it held, once the slot's lock
/// is released, unless `other` holds it too, as a song queued to play again.
fn cancel(slot: &Mutex<Option<Arc<Download>>>, other: &Mutex<Option<Arc<Download>>>) {
    let taken = slot.lock().unwrap().take();
    if let Some(download) = taken
        && !other
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|d| Arc::ptr_eq(d, &download))
    {
        download.cancel();
    }
}

/// Puts `tracker` in `slot`, returning the one it replaced unless that is the same tracker.
fn swap_tracker<T: ?Sized>(
    slot: &Mutex<Option<Arc<T>>>,
    tracker: &Option<Arc<T>>,
) -> Option<Arc<T>> {
    let prev = std::mem::replace(
        &mut *slot.lock().unwrap_or_else(PoisonError::into_inner),
        tracker.clone(),
    );
    if same_tracker(&prev, tracker) {
        None
    } else {
        prev
    }
}

// Compares addresses only: vtables can differ for one tracker across codegen units.
fn same_tracker<T: ?Sized>(a: &Option<Arc<T>>, b: &Option<Arc<T>>) -> bool {
    a.as_ref()
        .zip(b.as_ref())
        .is_some_and(|(a, b)| std::ptr::addr_eq(Arc::as_ptr(a), Arc::as_ptr(b)))
}

/// The gain that brings a track to YouTube's reference loudness, before the
/// level and the cap; a track with none measured is taken as at it.
fn loudness_gain(loudness_db: Option<f32>) -> f32 {
    loudness_db.map_or(1.0, |db| 10f32.powf(-db / 20.0))
}

/// The most a quiet track is turned up, +6 dB, as its peaks are unknown and
/// quiet tracks are often the dynamic ones; the lookahead limiter catches the rest.
const MAX_BOOST: f32 = 1.995_262_3;

/// How tracks are evened out: Normal to YouTube's reference loudness, Quiet
/// 6 dB under it, as Spotify's Quiet sits under its Normal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Normalise {
    Off,
    Quiet,
    Normal,
}

impl Normalise {
    pub fn index(self) -> i32 {
        self as i32
    }

    pub fn from_index(i: i32) -> Self {
        match i {
            0 => Normalise::Off,
            1 => Normalise::Quiet,
            _ => Normalise::Normal,
        }
    }

    /// The gain played for a track whose `loudness_gain` is `gain`. The cap
    /// comes after the level, so Quiet turns up as far as Normal does.
    fn apply(self, gain: f32) -> f32 {
        match self {
            Normalise::Off => 1.0,
            Normalise::Quiet => (gain * 0.5).min(MAX_BOOST),
            Normalise::Normal => gain.min(MAX_BOOST),
        }
    }
}

#[derive(Clone, Copy)]
struct TrackFormat {
    item_id: u64,
    sample_rate: u32,
    channels: usize,
    bit_depth: Option<u32>,
    file_size: u64,
    from_copy: bool,
    loudness_gain: f32,
}

impl TrackFormat {
    fn from_decoded(
        item_id: u64,
        decoder: &decode::Decoder,
        download: &Download,
        from_copy: bool,
        loudness_gain: f32,
    ) -> Self {
        Self {
            item_id,
            sample_rate: decoder.rate,
            channels: decoder.channels,
            bit_depth: decoder.bit_depth,
            file_size: download.total(),
            from_copy,
            loudness_gain,
        }
    }
}

#[derive(Default)]
struct FormatSlots {
    heard: Option<TrackFormat>,
    producing: Option<TrackFormat>,
    next: Option<TrackFormat>,
}

struct Shared {
    output: Mutex<Output>,
    /// The tracks' formats, apart from `output` so the UI never contends with the callback.
    formats: Mutex<FormatSlots>,
    /// The device's shared-mode mix rate, or 0 while no stream is open.
    device_output_rate: AtomicU32,
    paused: AtomicBool,
    /// Set by the device's error callback once its stream needs reopening.
    device_lost: AtomicBool,
    pause_on_unplug: AtomicBool,
    /// The volume and the loudness correction, as f32 bits.
    volume: AtomicU32,
    /// A `Normalise`, as its index.
    normalise: AtomicU8,
    loudness_gain: AtomicU32,
    /// The audible track's download.
    download: Mutex<Option<Arc<Download>>>,
    /// The queued track's download.
    next_download: Mutex<Option<Arc<Download>>>,
    /// The chosen output device's cpal ID, or `None` for the default.
    device: Mutex<Option<String>>,
    // Keeps the active trackers so callers can detach and retire them off-thread.
    beat_tracker: Mutex<Option<Arc<dyn BeatTracking>>>,
    vocal_tracker: Mutex<Option<Arc<dyn VocalTracking>>>,
    /// The players' sender, weak so the engine still ends when they all drop.
    wake: Weak<Sender<Command>>,
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            output: Mutex::new(Output {
                channels: 2,
                next_loudness: 1.0,
                speed: 1.0,
                fade: 1.0,
                ..Default::default()
            }),
            formats: Mutex::new(FormatSlots::default()),
            device_output_rate: AtomicU32::new(0),
            paused: AtomicBool::new(false),
            device_lost: AtomicBool::new(false),
            pause_on_unplug: AtomicBool::new(true),
            volume: AtomicU32::new(1f32.to_bits()),
            normalise: AtomicU8::new(Normalise::Normal as u8),
            loudness_gain: AtomicU32::new(1f32.to_bits()),
            download: Mutex::new(None),
            next_download: Mutex::new(None),
            device: Mutex::new(None),
            beat_tracker: Mutex::new(None),
            vocal_tracker: Mutex::new(None),
            wake: Weak::new(),
        }
    }
}

impl Shared {
    fn set_loudness(&self, gain: f32) {
        self.loudness_gain.store(gain.to_bits(), Ordering::Relaxed);
    }

    fn cancel_current(&self) {
        cancel(&self.download, &self.next_download);
    }

    fn cancel_next(&self) {
        cancel(&self.next_download, &self.download);
    }

    fn correction(&self, gain: f32) -> f32 {
        Normalise::from_index(self.normalise.load(Ordering::Relaxed).into()).apply(gain)
    }

    fn loudness(&self) -> f32 {
        self.correction(f32::from_bits(self.loudness_gain.load(Ordering::Relaxed)))
    }

    fn gain(&self) -> f32 {
        let volume = f32::from_bits(self.volume.load(Ordering::Relaxed));
        // Squared so the slider feels even to the ear.
        volume * volume * self.loudness()
    }
}

#[derive(Clone)]
pub struct Player {
    tx: Arc<Sender<Command>>,
    shared: Arc<Shared>,
}

impl Player {
    pub fn spawn(on_event: impl Fn(PlayerEvent) + Send + 'static) -> Self {
        let (tx, rx) = mpsc::channel();
        let tx = Arc::new(tx);
        let shared = Arc::new(Shared {
            wake: Arc::downgrade(&tx),
            ..Shared::default()
        });
        let engine_shared = Arc::clone(&shared);
        thread::Builder::new()
            .name("audio-engine".into())
            .spawn(move || Engine::new(rx, engine_shared, Box::new(on_event)).run())
            .expect("audio thread spawns");
        Self { tx, shared }
    }

    /// Loads a track in place of the current one, attaching an `AutomixKey` for
    /// cached analysis lookup and save. A pause is left as it is.
    pub fn load_cached(&self, spec: StreamSpec, cache_key: Option<AutomixKey>) {
        let (download, opening) = self.start(spec, false);
        // Cancelled before the engine hears, so a decoder blocked on the old
        // download wakes up, unless the old one is playing again.
        let old = self
            .shared
            .download
            .lock()
            .unwrap()
            .replace(Arc::clone(&download));
        download.set_paused(self.is_paused());
        self.shared.cancel_next();
        if let Some(old) = old.filter(|old| !Arc::ptr_eq(old, &download)) {
            old.cancel();
        }
        let _ = self.tx.send(Command::Load(opening, download, cache_key));
    }

    /// Queues the track to follow the current one by `transition`, attaching an
    /// `AutomixKey` for cached analysis lookup and save. Its download starts now.
    pub fn queue_next_cached(
        &self,
        spec: StreamSpec,
        transition: Transition,
        sung: Sung,
        cache_key: Option<AutomixKey>,
    ) {
        self.shared.cancel_next();
        let (download, opening) = self.start(spec, true);
        *self.shared.next_download.lock().unwrap() = Some(Arc::clone(&download));
        let _ = self.tx.send(Command::Queue(
            opening, download, transition, sung, cache_key,
        ));
    }

    /// Refreshes where the current and next songs are sung so an unstarted Automix blend replans.
    pub fn update_next_sung(&self, sung: Sung) {
        let _ = self.tx.send(Command::UpdateNextSung(sung));
    }

    // Swaps the active beat tracker, notifies the engine, and returns any replaced tracker.
    pub fn set_beat_tracker(
        &self,
        tracker: Option<Arc<dyn BeatTracking>>,
    ) -> Option<Arc<dyn BeatTracking>> {
        let prev = swap_tracker(&self.shared.beat_tracker, &tracker);
        let _ = self.tx.send(Command::BeatTracker(tracker));
        prev
    }

    // Swaps the active vocal tracker, notifies the engine, and returns any replaced tracker.
    pub fn set_vocal_tracker(
        &self,
        tracker: Option<Arc<dyn VocalTracking>>,
    ) -> Option<Arc<dyn VocalTracking>> {
        let prev = swap_tracker(&self.shared.vocal_tracker, &tracker);
        let _ = self.tx.send(Command::VocalTracker(tracker));
        prev
    }

    /// Sets or clears the persistent store for cached Automix analyses.
    pub fn set_automix_store(&self, store: Option<Arc<dyn AutomixStore>>) {
        let _ = self.tx.send(Command::AutomixStore(store));
    }

    /// Starts the spec's download, or reuses the current one when whole (replay)
    /// or the already-queued next download when starting that track directly.
    fn start(&self, mut spec: StreamSpec, upcoming: bool) -> (Arc<Download>, Opening) {
        let paused = self.is_paused();
        let download = match spec.input {
            Input::Stream(stream) => {
                let StreamInput {
                    source,
                    refresh,
                    keep,
                    transfer,
                    redirected_url,
                } = *stream;
                self.start_stream(
                    source,
                    refresh,
                    keep,
                    transfer,
                    redirected_url,
                    upcoming,
                    paused,
                    &mut spec.opening,
                )
            }
            Input::File(path) => Download::open(path),
        };
        (download, spec.opening)
    }

    #[allow(clippy::too_many_arguments)]
    fn start_stream(
        &self,
        source: Source,
        refresh: Refresh,
        keep: Option<Keep>,
        transfer: Option<TransferGuard>,
        redirected_url: Option<String>,
        upcoming: bool,
        paused: bool,
        opening: &mut Opening,
    ) -> Arc<Download> {
        if let Some(download) = self.held(&source.url) {
            opening.from_copy = true;
            return download;
        }
        if !upcoming && let Some(download) = self.queued_next(&source.url) {
            if download.whole(&source.url) {
                opening.from_copy = true;
            }
            download.promote_from_upcoming(paused);
            return download;
        }
        if upcoming {
            Download::start_upcoming(source, refresh, keep, paused)
        } else {
            Download::start_shared(source, refresh, keep, paused, transfer, redirected_url)
        }
    }

    fn held(&self, url: &str) -> Option<Arc<Download>> {
        let current = self.shared.download.lock().unwrap();
        current.as_ref().filter(|d| d.whole(url)).cloned()
    }

    fn queued_next(&self, url: &str) -> Option<Arc<Download>> {
        let next = self.shared.next_download.lock().unwrap();
        next.as_ref().filter(|d| d.reusable(url)).cloned()
    }

    /// Whether the current download holds all of `url`, to play it again.
    pub fn holds(&self, url: &str) -> bool {
        self.held(url).is_some()
    }

    pub fn clear_next(&self) {
        self.shared.cancel_next();
        let _ = self.tx.send(Command::ClearNext);
    }

    pub fn stop(&self) {
        self.shared.cancel_current();
        self.halt();
    }

    /// Stops as `stop` does, but fades out what the device has queued over a
    /// moment, for the track loaded next to start under.
    pub fn skip(&self) {
        self.shared.cancel_current();
        self.halt_with(Command::Skip);
    }

    /// Stops the sound but keeps the current download, for a replay to load.
    pub fn halt(&self) {
        self.halt_with(Command::Stop);
    }

    fn halt_with(&self, command: Command) {
        self.shared.cancel_next();
        let _ = self.tx.send(command);
    }

    pub fn seek(&self, secs: f64) {
        let _ = self.tx.send(Command::Seek(secs));
    }

    /// Loops song seconds `start..end` of the current track, or stops looping.
    pub fn set_loop(&self, span: Option<(f64, f64)>) {
        let _ = self.tx.send(Command::Loop(span));
    }

    pub fn set_paused(&self, paused: bool) {
        // The flag silences the callback at once; the engine then stops the
        // device, which cpal does asynchronously. The command must follow
        // every change of the flag, as the engine sleeps while paused.
        self.shared.paused.store(paused, Ordering::Relaxed);
        let current = self.shared.download.lock().unwrap().clone();
        let next = self.shared.next_download.lock().unwrap().clone();
        if let Some(d) = current {
            d.set_paused(paused);
        }
        if let Some(d) = next {
            d.set_paused(paused);
        }
        let _ = self.tx.send(Command::Pause);
    }

    pub fn set_pause_on_unplug(&self, on: bool) {
        self.shared.pause_on_unplug.store(on, Ordering::Relaxed);
    }

    pub fn is_paused(&self) -> bool {
        self.shared.paused.load(Ordering::Relaxed)
    }

    pub fn set_volume(&self, volume: f32) {
        self.shared
            .volume
            .store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    /// Shapes the sound with each band's gain, or plays it as it is.
    pub fn set_equaliser(&self, gains: Option<eq::Gains>) {
        self.shared.output.lock().unwrap().eq.set(gains);
    }

    /// Fades the sound out over `SLEEP_FADE` before `at`, the sleep timer's
    /// pause, or back in should it be off or moved on.
    pub fn set_sleep_fade(&self, at: Option<Instant>) {
        self.shared.output.lock().unwrap().sleep_at = at;
    }

    /// For headphones: each side's lows fed a little into the other, as
    /// from speakers.
    pub fn set_crossfeed(&self, crossfeed: Crossfeed) {
        self.shared.output.lock().unwrap().stereo.crossfeed = crossfeed;
    }

    pub fn set_widen(&self, on: bool) {
        self.shared.output.lock().unwrap().stereo.widen = on;
    }

    pub fn set_mono(&self, on: bool) {
        self.shared.output.lock().unwrap().stereo.mono = on;
    }

    /// From -1, the left side alone, to 1, the right.
    pub fn set_balance(&self, balance: f32) {
        self.shared.output.lock().unwrap().stereo.balance = balance.clamp(-1.0, 1.0);
    }

    /// Plays the music as in a room, a hall or a cathedral, or as it is. Its
    /// lines are built and freed here, outside the lock the device waits on.
    pub fn set_reverb(&self, reverb: Reverb) {
        let mut wanted = self
            .shared
            .output
            .lock()
            .unwrap()
            .reverb
            .wants_lines(reverb);
        loop {
            let built =
                wanted.map_or_else(Vec::new, |(rate, channels)| reverb::lines(rate, channels));
            let mut output = self.shared.output.lock().unwrap();
            // A device opening or the old lines freed meanwhile wants others.
            let now = output.reverb.wants_lines(reverb);
            if now == wanted {
                let freed = output.reverb.set(reverb, built);
                let retiring = output.reverb.retiring();
                drop(output);
                drop(freed);
                if retiring {
                    let _ = self.tx.send(Command::Retire);
                }
                return;
            }
            drop(output);
            wanted = now;
        }
    }

    /// How much of the space is heard, from 0 to 1; 0.5 is its own level.
    pub fn set_reverb_mix(&self, mix: f32) {
        self.shared.output.lock().unwrap().reverb.mix = mix.clamp(0.0, 1.0);
    }

    /// Plays through the device with this cpal ID, or the default.
    pub fn set_output_device(&self, id: Option<String>) {
        *self.shared.device.lock().unwrap() = id;
        let _ = self.tx.send(Command::Reopen);
    }

    /// Changes the tempo and keeps the pitch: the engine stretches what it
    /// decodes, and the position stays in song time.
    pub fn set_speed(&self, speed: f32) {
        let speed = speed.clamp(MIN_SPEED, MAX_SPEED);
        let _ = self.tx.send(Command::Speed(f64::from(speed)));
    }

    /// Cuts silence before a song starts and after it ends, never inside it.
    pub fn set_skip_silence(&self, on: bool) {
        let _ = self.tx.send(Command::SkipSilence(on));
    }

    /// Opens a silent 48 kHz stereo stream early so cold hardware wakes behind resolve.
    pub fn prepare(&self) {
        let _ = self.tx.send(Command::Prepare);
    }

    // Frees idle beat model weights and closes a paused or stopped output stream.
    pub fn trim_idle(&self) {
        let _ = self.tx.send(Command::TrimIdle);
    }

    pub fn set_normalise(&self, normalise: Normalise) {
        let prev = self
            .shared
            .normalise
            .swap(normalise as u8, Ordering::Relaxed);
        if prev != normalise as u8 {
            let _ = self.tx.send(Command::ReplanAutomix);
        }
    }

    pub fn position(&self) -> f64 {
        self.shared.output.lock().unwrap().position()
    }

    pub fn is_buffering(&self) -> bool {
        self.shared.output.lock().unwrap().underrun
    }

    /// Fraction of the current stream downloaded.
    pub fn buffered(&self) -> f32 {
        self.shared
            .download
            .lock()
            .unwrap()
            .as_ref()
            .map_or(0.0, |d| d.progress())
    }

    /// Read from the engine's snapshot, never the output lock the device callback holds.
    pub fn playing_format(&self, item_id: u64) -> Option<PlayingFormat> {
        if item_id == 0 {
            return None;
        }
        let slot = {
            let slots = self
                .shared
                .formats
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            [slots.heard, slots.producing, slots.next]
                .into_iter()
                .flatten()
                .find(|slot| slot.item_id == item_id)?
        };
        let norm = Normalise::from_index(self.shared.normalise.load(Ordering::Relaxed).into());
        let gain = match norm {
            Normalise::Off => None,
            Normalise::Quiet | Normalise::Normal => Some(norm.apply(slot.loudness_gain)),
        };
        let output_rate = match self.shared.device_output_rate.load(Ordering::Relaxed) {
            0 => None,
            rate => Some(rate),
        };
        Some(PlayingFormat {
            sample_rate: slot.sample_rate,
            channels: slot.channels,
            bit_depth: slot.bit_depth,
            file_size: slot.file_size,
            from_copy: slot.from_copy,
            gain,
            output_rate,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use decode::{Decoded, Decoder};
    #[test]
    fn plays_a_file_from_disk() {
        let path = std::env::temp_dir().join(format!("lily-play-{}.wav", std::process::id()));
        crate::local::tests::write_wav(&path, &[0.0; 8_000], 8_000, 1);
        let download = Download::open(path.clone());
        let mut decoder = Decoder::open(download.reader(), "").unwrap();
        let mut samples = Vec::new();
        while let Ok(Decoded::Samples) = decoder.decode_next(&mut samples) {}
        std::fs::remove_file(&path).unwrap();
        assert_eq!((decoder.rate, decoder.channels), (8000, 1));
        assert_eq!(samples.len(), 8000, "a second of it");
    }

    #[test]
    fn cancels_a_download_only_once_neither_slot_holds_it() {
        use std::io::Read;
        let missing = std::env::temp_dir()
            .join("lily-no-such-folder")
            .join("a.flac");
        let download = Download::open(missing);
        let slot = || Mutex::new(Some(Arc::clone(&download)));
        let (current, next) = (slot(), slot());
        let error = || download.reader().read(&mut [0; 4]).unwrap_err().to_string();
        cancel(&next, &current);
        assert!(error().contains("couldn't open"), "{}", error());
        cancel(&current, &next);
        assert_eq!(error(), "download cancelled");
    }

    #[test]
    fn applies_the_next_tracks_loudness() {
        let near = |a: f32, b: f32| (a - b).abs() < 0.001;
        let normal = |db| Normalise::Normal.apply(loudness_gain(db));
        let quiet = |db| Normalise::Quiet.apply(loudness_gain(db));
        assert_eq!(normal(None), 1.0, "unmeasured, taken as at the reference");
        assert!(near(normal(Some(6.0)), 0.501), "loud tracks turned down");
        assert!(near(normal(Some(-3.0)), 1.413), "quiet ones turned up");
        assert!(near(normal(Some(-5.0)), 1.778), "by up to 6 dB");
        assert_eq!(normal(Some(-20.0)), MAX_BOOST, "but only so far");
        assert_eq!(quiet(None), 0.5);
        assert!(near(quiet(Some(6.0)), 0.251), "6 dB under Normal");
        assert!(near(quiet(Some(-9.0)), 1.409));
        assert_eq!(quiet(Some(-20.0)), MAX_BOOST);
        assert_eq!(Normalise::Off.apply(loudness_gain(Some(6.0))), 1.0);
        for level in [Normalise::Off, Normalise::Quiet, Normalise::Normal] {
            assert_eq!(Normalise::from_index(level.index()), level);
        }
    }

    #[test]
    fn set_beat_tracker_returns_detached_tracker_without_blocking_unload() {
        use std::sync::atomic::AtomicUsize;

        struct SpyTracker {
            unloads: AtomicUsize,
            retires: AtomicUsize,
        }
        impl BeatTracking for SpyTracker {
            fn seed(&self, _: &[f32], _: &AtomicBool) -> Result<Option<Seed>, String> {
                Ok(None)
            }
            fn unload(&self) {
                self.unloads.fetch_add(1, Ordering::Relaxed);
            }
            fn retire_and_unload(&self) {
                self.retires.fetch_add(1, Ordering::Relaxed);
            }
        }

        let (tx, rx) = mpsc::channel();
        let player = Player {
            tx: Arc::new(tx),
            shared: Arc::new(Shared::default()),
        };
        let spy = Arc::new(SpyTracker {
            unloads: AtomicUsize::new(0),
            retires: AtomicUsize::new(0),
        });
        assert!(player.set_beat_tracker(Some(spy.clone())).is_none());
        assert!(matches!(rx.try_recv(), Ok(Command::BeatTracker(Some(_)))));
        assert!(player.set_beat_tracker(Some(spy.clone())).is_none());
        assert!(matches!(rx.try_recv(), Ok(Command::BeatTracker(Some(_)))));

        let detached = player
            .set_beat_tracker(None)
            .expect("returns detached tracker");
        assert!(matches!(rx.try_recv(), Ok(Command::BeatTracker(None))));
        assert_eq!(spy.unloads.load(Ordering::Relaxed), 0);
        assert_eq!(spy.retires.load(Ordering::Relaxed), 0);

        detached.unload();
        detached.retire_and_unload();
        assert_eq!(spy.unloads.load(Ordering::Relaxed), 1);
        assert_eq!(spy.retires.load(Ordering::Relaxed), 1);
        assert!(player.set_beat_tracker(None).is_none());
    }

    #[test]
    fn sung_normalises_exact_ends_and_normalise_triggers_replan() {
        assert_eq!(Sung::normalised_exact_ends(None, 2), None);
        assert_eq!(
            Sung::normalised_exact_ends(Some(vec![false, false]), 2),
            None
        );
        assert_eq!(Sung::normalised_exact_ends(Some(vec![true]), 2), None);
        assert_eq!(
            Sung::normalised_exact_ends(Some(vec![false, true]), 2),
            Some(vec![false, true])
        );
        let sung = Sung::new(Some(vec![1.0..2.0]), None, Some(vec![true]));
        assert_eq!(sung.current_exact_ends, Some(vec![true]));

        let (tx, rx) = mpsc::channel();
        let player = Player {
            tx: Arc::new(tx),
            shared: Arc::new(Shared::default()),
        };
        // Default is Normal, so setting Normal again doesn't emit a redundant ReplanAutomix.
        player.set_normalise(Normalise::Normal);
        assert!(rx.try_recv().is_err());
        player.set_normalise(Normalise::Quiet);
        assert!(matches!(rx.try_recv(), Ok(Command::ReplanAutomix)));
    }

    #[test]
    fn playing_format_handles_slots_normalisation_and_output_rate() {
        let (tx, _rx) = mpsc::channel();
        let shared = Arc::new(Shared::default());
        let player = Player {
            tx: Arc::new(tx),
            shared: Arc::clone(&shared),
        };
        assert_eq!(player.playing_format(0), None);
        assert_eq!(player.playing_format(1), None);

        let heard = TrackFormat {
            item_id: 10,
            sample_rate: 44_100,
            channels: 2,
            bit_depth: Some(24),
            file_size: 4096,
            from_copy: true,
            loudness_gain: loudness_gain(Some(6.0)),
        };
        let producing = TrackFormat {
            item_id: 11,
            sample_rate: 48_000,
            channels: 2,
            bit_depth: None,
            file_size: 8192,
            from_copy: false,
            loudness_gain: loudness_gain(Some(-3.0)),
        };
        let next = TrackFormat {
            item_id: 12,
            sample_rate: 96_000,
            channels: 1,
            bit_depth: Some(16),
            file_size: 2048,
            from_copy: false,
            loudness_gain: 1.0,
        };
        {
            let mut slots = shared.formats.lock().unwrap();
            slots.heard = Some(heard);
            slots.producing = Some(producing);
            slots.next = Some(next);
        }

        assert_eq!(player.playing_format(0), None);
        assert_eq!(player.playing_format(99), None);
        assert_eq!(
            player.playing_format(10),
            Some(PlayingFormat {
                sample_rate: 44_100,
                channels: 2,
                bit_depth: Some(24),
                file_size: 4096,
                from_copy: true,
                gain: Some(Normalise::Normal.apply(heard.loudness_gain)),
                output_rate: None,
            })
        );

        shared.device_output_rate.store(48_000, Ordering::Relaxed);
        player.set_normalise(Normalise::Quiet);
        assert_eq!(
            player.playing_format(11),
            Some(PlayingFormat {
                sample_rate: 48_000,
                channels: 2,
                bit_depth: None,
                file_size: 8192,
                from_copy: false,
                gain: Some(Normalise::Quiet.apply(producing.loudness_gain)),
                output_rate: Some(48_000),
            })
        );

        player.set_normalise(Normalise::Off);
        assert_eq!(
            player.playing_format(12),
            Some(PlayingFormat {
                sample_rate: 96_000,
                channels: 1,
                bit_depth: Some(16),
                file_size: 2048,
                from_copy: false,
                gain: None,
                output_rate: Some(48_000),
            })
        );

        // heard takes priority over producing when both hold the same item id
        {
            let mut slots = shared.formats.lock().unwrap();
            slots.producing = Some(TrackFormat {
                item_id: 10,
                sample_rate: 48_000,
                ..producing
            });
        }
        assert_eq!(player.playing_format(10).unwrap().sample_rate, 44_100);

        {
            let mut slots = shared.formats.lock().unwrap();
            *slots = FormatSlots::default();
        }
        assert_eq!(player.playing_format(10), None);
    }
}
