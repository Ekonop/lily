//! The sample queue the output device drains, and the device callback.

use std::{
    collections::VecDeque,
    sync::{PoisonError, atomic::Ordering},
    time::{Duration, Instant},
};

use super::{Shared, engine::Stretch, eq::Equaliser, limiter::Limiter, reverb, stereo::Stereo};

/// How long a pause fades out and a resume fades back in.
pub(super) const PAUSE_FADE: Duration = Duration::from_millis(200);
/// The sleep timer's fade, before it pauses.
pub const SLEEP_FADE: Duration = Duration::from_secs(30);

/// State shared with the device callback.
#[derive(Default)]
pub(super) struct Output {
    pub(super) samples: VecDeque<f32>,
    pub(super) rate: u32,
    pub(super) channels: usize,
    /// Position of the first queued sample, in seconds.
    pub(super) base_secs: f64,
    pub(super) frames_played: u64,
    /// Set by the device callback when the queue ran dry.
    pub(super) underrun: bool,
    /// True while a track is loaded, so a prepared silent stream never flags underrun.
    pub(super) loaded: bool,
    /// The frame count at which the queued track's samples start, once its
    /// samples follow the current track's in the queue.
    pub(super) switch_at: Option<u64>,
    /// The queued track's loudness correction, applied as it starts.
    pub(super) next_loudness: f32,
    /// Where the queued track's first queued sample lies, past any leading
    /// silence cut for a crossfade.
    pub(super) next_base_secs: f64,
    /// Set by the device callback once the queued track is audible.
    pub(super) advanced: bool,
    pub(super) eq: Equaliser,
    pub(super) stereo: Stereo,
    pub(super) reverb: reverb::Stage,
    /// The gain the last callback ended on, which the next ramps from, so a
    /// volume change, seek or fresh start never steps and clicks.
    pub(super) gain: f32,
    /// 0 to 1, easing out over `PAUSE_FADE` on a pause and back in on play,
    /// and down over `SLEEP_FADE` before the sleep timer pauses.
    pub(super) fade: f32,
    /// When the sleep timer pauses, for the fade before it.
    pub(super) sleep_at: Option<Instant>,
    pub(super) limiter: Limiter,
    /// Current track's stretched frames, keeping reported position in song time.
    pub(super) warp: Option<Warp>,
    /// Incoming track's stretch curve, installed when playback crosses `switch_at`.
    pub(super) next_warp: Option<Warp>,
    /// Song seconds a second of the queue holds, the speed it was stretched to.
    pub(super) speed: f64,
    /// The frame where an A-B loop's jump back sits in the queue, and the song time it lands on.
    pub(super) loop_back: Option<(u64, f64)>,
}

/// The current track's frames `from..until` played along `curve`.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Warp {
    pub(super) from: u64,
    pub(super) until: u64,
    pub(super) curve: Stretch,
}

impl Warp {
    pub(super) fn song_frames(&self, played: u64) -> f64 {
        // Never panics, unlike a clamp, as this runs in the device callback.
        let warped = played.min(self.until).saturating_sub(self.from);
        (played - warped) as f64 + self.curve.song_frames(warped as f64)
    }
}

impl Output {
    pub(super) fn position(&self) -> f64 {
        self.position_at(self.frames_played)
    }

    pub(super) fn position_at(&self, played: u64) -> f64 {
        if self.rate == 0 {
            return self.base_secs;
        }
        if let Some((at, base)) = self.loop_back
            && played >= at
        {
            return base + self.speed * (played - at) as f64 / self.rate as f64;
        }
        let song = self
            .warp
            .as_ref()
            .map_or(played as f64, |w| w.song_frames(played));
        self.base_secs + self.speed * song / self.rate as f64
    }

    pub(super) fn reset(&mut self, base_secs: f64) {
        self.samples.clear();
        self.restart_clock(base_secs);
        // What follows a seek or load fades in, from no limiting, and what
        // the limiter still held fades out rather than clicking.
        self.gain = 0.0;
        self.limiter.cut();
        self.stereo.reset();
        // Whether or not the format change it ramped out for came.
        self.reverb.closing = false;
    }

    /// Counts time on from `base_secs`, dropping any switch, loop or warp to come.
    pub(super) fn restart_clock(&mut self, base_secs: f64) {
        self.base_secs = base_secs;
        self.frames_played = 0;
        self.switch_at = None;
        self.loop_back = None;
        self.warp = None;
        self.next_warp = None;
    }

    // Swaps out the sample queue so callers drop its heap buffer outside the mutex.
    pub(super) fn take_samples(&mut self) -> VecDeque<f32> {
        std::mem::take(&mut self.samples)
    }

    /// Counts `frames` as played. Returns the next track's loudness
    /// correction when they cross into it, which then counts from its start.
    fn played(&mut self, frames: u64) -> Option<f32> {
        self.frames_played += frames;
        if let Some((at, base)) = self.loop_back
            && self.frames_played >= at
        {
            self.frames_played -= at;
            self.base_secs = base;
            self.loop_back = None;
            self.warp = None;
            // Queued after the jump, so it counts from it too.
            if let Some(switch) = &mut self.switch_at {
                *switch = switch.saturating_sub(at);
            }
        }
        self.fold_warp();
        let at = self.switch_at?;
        if self.frames_played < at {
            return None;
        }
        self.frames_played -= at;
        self.base_secs = self.next_base_secs;
        self.switch_at = None;
        self.warp = self.next_warp.take();
        self.fold_warp();
        self.advanced = true;
        Some(self.next_loudness)
    }

    fn fold_warp(&mut self) {
        if self
            .warp
            .as_ref()
            .is_some_and(|w| self.frames_played >= w.until)
        {
            self.base_secs =
                self.position() - self.speed * self.frames_played as f64 / self.rate as f64;
            self.warp = None;
        }
    }
}

#[cfg(target_arch = "x86_64")]
struct DazFtzGuard(u32);

#[cfg(target_arch = "x86_64")]
impl DazFtzGuard {
    /// Sets SSE DAZ (0x0040) and FTZ (0x8000) in MXCSR for the callback so
    /// subnormals never stall IIR filters, restoring the prior state on drop.
    #[inline]
    fn enter() -> Self {
        let mut prev: u32 = 0;
        // SAFETY: SSE2 is guaranteed on x86_64 and storing thread-local MXCSR
        // into a valid stack `u32` has no other memory effects.
        unsafe {
            std::arch::asm!(
                "stmxcsr [{}]",
                in(reg) &mut prev,
                options(nostack, preserves_flags),
            );
        }
        let next = prev | 0x8040;
        if next != prev {
            // SAFETY: Setting DAZ+FTZ in thread-local MXCSR is valid on x86_64
            // and `Drop` restores the original bits on exit.
            unsafe {
                std::arch::asm!(
                    "ldmxcsr [{}]",
                    in(reg) &next,
                    options(nostack, readonly, preserves_flags),
                );
            }
        }
        Self(prev)
    }
}

#[cfg(target_arch = "x86_64")]
impl Drop for DazFtzGuard {
    #[inline]
    fn drop(&mut self) {
        if self.0 & 0x8040 != 0x8040 {
            let prev = self.0;
            // SAFETY: Restores the exact thread-local MXCSR saved in `enter`.
            unsafe {
                std::arch::asm!(
                    "ldmxcsr [{}]",
                    in(reg) &prev,
                    options(nostack, readonly, preserves_flags),
                );
            }
        }
    }
}

/// Device callback: drains the queue, fading out into silence while paused.
pub(super) fn fill(shared: &Shared, data: &mut [f32], device_rate: u32) {
    #[cfg(target_arch = "x86_64")]
    let _daz_ftz = DazFtzGuard::enter();
    let paused = shared.paused.load(Ordering::Relaxed);
    // Blocks rather than try_lock: other holders take microseconds, and a skipped
    // callback would be an audible gap. A poisoned lock still plays.
    let mut output = shared.output.lock().unwrap_or_else(PoisonError::into_inner);
    // Faded out, or cut by a seek, load or new stream, while paused: nothing
    // is drained, though a reverb rings out.
    let silenced = paused && (output.fade == 0.0 || output.gain == 0.0);
    if silenced {
        // So play fades back in from nothing.
        output.fade = 0.0;
    }
    let channels = output.channels.max(1);
    let n = if silenced {
        0
    } else {
        data.len().min(output.samples.len())
    };
    let n = n - n % channels;
    let rests = output.reverb.rests(silenced, n > 0);
    if n == 0 && rests && output.limiter.drained() {
        data.fill(0.0);
        if !silenced {
            if !data.is_empty() {
                output.gain = 0.0;
            }
            output.underrun = !data.is_empty() && output.loaded && output.rate > 0;
        }
        return;
    }
    let target = shared.gain();
    let fade_to = match output.sleep_at {
        _ if paused => 0.0,
        Some(at) => {
            let left = at.saturating_duration_since(Instant::now()).as_secs_f32();
            (left / SLEEP_FADE.as_secs_f32()).min(1.0)
        }
        None => 1.0,
    };
    let fade_step = 1.0 / (PAUSE_FADE.as_secs_f32() * device_rate.max(1) as f32);
    let frames = n / channels;
    // Frames from the queued track's first take its loudness at once, as a
    // crossfade's tail was scaled for it.
    let split = output.switch_at.map_or(frames, |at| {
        at.saturating_sub(output.frames_played).min(frames as u64) as usize
    });
    let next = shared.correction(output.next_loudness) / shared.loudness();
    let (from, mut fade) = (output.gain, output.fade);
    if n > 0 {
        let (s1, s2) = output.samples.as_slices();
        let a_len = n.min(s1.len());
        let a = &s1[..a_len];
        let b = &s2[..n - a_len];
        if from == target && fade == fade_to && split == frames {
            let g = target * fade * fade;
            if g == 1.0 {
                data[..a_len].copy_from_slice(a);
                if !b.is_empty() {
                    data[a_len..n].copy_from_slice(b);
                }
            } else {
                for (out, &s) in data[..a_len].iter_mut().zip(a) {
                    *out = s * g;
                }
                for (out, &s) in data[a_len..n].iter_mut().zip(b) {
                    *out = s * g;
                }
            }
        } else {
            data[..a_len].copy_from_slice(a);
            if !b.is_empty() {
                data[a_len..n].copy_from_slice(b);
            }
            let step = (target - from) / frames.max(1) as f32;
            for (frame, out) in data[..n].chunks_exact_mut(channels).enumerate() {
                fade = if fade < fade_to {
                    (fade + fade_step).min(fade_to)
                } else {
                    (fade - fade_step).max(fade_to)
                };
                // Squared, as the volume is, so the fade sounds even.
                let gain = (from + step * (frame + 1) as f32) * fade * fade;
                let gain = if frame < split { gain } else { gain * next };
                for sample in out {
                    *sample *= gain;
                }
            }
        }
        drop(output.samples.drain(..n));
    }
    output.fade = fade;
    data[n..].fill(0.0);
    output.eq.process(&mut data[..n], device_rate, channels);
    let whole = data.len() - data.len() % channels;
    // Past the music too, so its tail rings on into the silence after.
    let wet = if rests {
        n
    } else {
        (output.reverb).process(&mut data[..whole], device_rate, channels, silenced);
        whole
    };
    // After the reverb, so balance, mono and crossfeed shape its tail too.
    output
        .stereo
        .process(&mut data[..wet], device_rate, channels);
    // Last, over the whole buffer so what it holds back plays out; skipped
    // when there's nothing to play and nothing held.
    if wet > 0 || !output.limiter.drained() {
        output
            .limiter
            .process(&mut data[..whole], device_rate, channels);
    }
    let crossed = output.played(frames as u64);
    if let Some(loudness) = crossed {
        shared.set_loudness(loudness);
    }
    output.gain = if n < data.len() {
        // Cut short by the queue running dry, so what comes next fades in.
        0.0
    } else if crossed.is_some() {
        target * next
    } else {
        target
    };
    output.underrun = n < data.len() && output.loaded && output.rate > 0 && !silenced;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output() -> Output {
        Output {
            rate: 48_000,
            channels: 2,
            base_secs: 30.0,
            next_loudness: 0.5,
            speed: 1.0,
            fade: 1.0,
            ..Default::default()
        }
    }

    #[test]
    fn counts_frames_without_a_queued_track() {
        let mut out = output();
        assert_eq!(out.played(48_000), None);
        assert_eq!(out.position(), 31.0);
        assert!(!out.advanced);
    }

    #[test]
    fn crosses_into_the_queued_track_at_its_first_frame() {
        let mut out = output();
        out.switch_at = Some(1_000);
        assert_eq!(out.played(600), None, "still the current track");
        assert_eq!(out.played(600), Some(0.5), "crossed, with its loudness");
        assert!(out.advanced);
        assert_eq!(out.switch_at, None);
        assert_eq!(out.frames_played, 200, "the next track's frames so far");
        assert_eq!(out.base_secs, 0.0);
    }

    fn shared(loudness: f32) -> Shared {
        use std::sync::{
            Mutex,
            atomic::{AtomicBool, AtomicU8, AtomicU32},
        };
        Shared {
            output: Mutex::new(Output {
                samples: vec![1.0; 48].into(),
                gain: loudness,
                ..output()
            }),
            formats: Mutex::new(Default::default()),
            device_output_rate: AtomicU32::new(0),
            paused: AtomicBool::new(false),
            device_lost: AtomicBool::new(false),
            pause_on_unplug: AtomicBool::new(false),
            volume: AtomicU32::new(1f32.to_bits()),
            normalise: AtomicU8::new(crate::audio::Normalise::Normal as u8),
            loudness_gain: AtomicU32::new(loudness.to_bits()),
            download: Mutex::new(None),
            next_download: Mutex::new(None),
            device: Mutex::new(None),
            beat_tracker: Mutex::new(None),
            vocal_tracker: Mutex::new(None),
            wake: std::sync::Weak::new(),
        }
    }

    #[test]
    fn the_queued_track_takes_its_loudness_at_its_first_frame() {
        let shared = shared(0.25);
        shared.output.lock().unwrap().switch_at = Some(3);
        let mut data = [0.0; 12];
        fill(&shared, &mut data, 48_000);
        assert_eq!(data[..6], [0.25; 6], "the current track");
        assert_eq!(data[6..], [0.5; 6], "the next, within the same callback");
        assert_eq!(
            f32::from_bits(shared.loudness_gain.load(Ordering::Relaxed)),
            0.5
        );
        fill(&shared, &mut data, 48_000);
        assert_eq!(data, [0.5; 12], "and on from there");
    }

    #[test]
    fn a_boosted_track_crosses_into_a_cut_one() {
        let shared = shared(1.25);
        let mut out = shared.output.lock().unwrap();
        out.samples = vec![0.25; 48].into();
        out.switch_at = Some(3);
        drop(out);
        let mut data = [0.0; 12];
        fill(&shared, &mut data, 48_000);
        assert_eq!(data[..6], [0.3125; 6], "boosted");
        assert_eq!(data[6..], [0.125; 6], "cut, as it starts");

        let loud = self::shared(1.25);
        {
            let mut out = loud.output.lock().unwrap();
            out.limiter.prepare(48_000, 2);
            out.samples = vec![1.0; 960].into();
        }
        let mut data = [0.0; 960];
        fill(&loud, &mut data, 48_000);
        assert_eq!(data[..190], [0.0; 190], "2 ms held back");
        let ceiling = 10f32.powf(-1.0 / 20.0);
        let near = |s: &f32| (s - ceiling).abs() < 1e-5;
        assert!(data[190..].iter().all(near), "boosted, limited to -1 dB");
    }

    #[test]
    fn pausing_and_playing_fade_over_a_moment() {
        // A rate whose fade steps are exact in binary.
        const RATE: u32 = 40_960;
        let shared = shared(1.0);
        shared.output.lock().unwrap().samples = vec![1.0; 48_000].into();
        shared.paused.store(true, Ordering::Relaxed);
        // Half the fade a callback.
        let mut data = vec![0.0; 8_192];
        fill(&shared, &mut data, RATE);
        assert!(data[0] < 1.0 && data[0] > 0.999, "{}", data[0]);
        assert_eq!(data[8_190], 0.25, "half way, squared");
        fill(&shared, &mut data, RATE);
        assert_eq!(data[8_190..], [0.0; 2], "out");
        fill(&shared, &mut data, RATE);
        assert!(data.iter().all(|&s| s == 0.0), "then silent");
        let left = shared.output.lock().unwrap().samples.len();
        assert_eq!(left, 48_000 - 2 * 8_192, "drained only while fading");

        shared.paused.store(false, Ordering::Relaxed);
        fill(&shared, &mut data, RATE);
        assert!(data[0] > 0.0 && data[0] < 1e-6, "from nothing");
        assert_eq!(data[8_190], 0.25, "fading in");
        fill(&shared, &mut data, RATE);
        assert_eq!(data[8_190..], [1.0; 2], "all the way");
    }

    #[test]
    fn a_seek_or_load_while_paused_fades_the_held_audio_out() {
        let shared = shared(1.0);
        {
            let mut out = shared.output.lock().unwrap();
            out.limiter.prepare(48_000, 2);
            out.samples = vec![1.0; 48_000].into();
        }
        shared.paused.store(true, Ordering::Relaxed);
        let mut data = vec![0.0; 960];
        fill(&shared, &mut data, 48_000);
        {
            let mut out = shared.output.lock().unwrap();
            out.reset(5.0);
            out.samples = vec![1.0; 96].into();
        }
        fill(&shared, &mut data, 48_000);
        // The limiter's held 2 ms fades out rather than clicking off.
        assert!(data[0] > 0.5, "{}", data[0]);
        assert!(data[..190].windows(2).all(|w| w[1] <= w[0]), "falling");
        assert!(data[189] < 0.01, "{}", data[189]);
        assert!(data[190..].iter().all(|&s| s == 0.0));
        assert_eq!(shared.output.lock().unwrap().samples.len(), 96);

        shared.paused.store(false, Ordering::Relaxed);
        fill(&shared, &mut data, 48_000);
        assert_eq!(data[..190], [0.0; 190], "nothing left held");
        assert!(data[190] > 0.0 && data[190] < 1e-4, "fades in from nothing");
    }

    #[test]
    fn the_sleep_timer_fades_over_its_last_thirty_seconds() {
        let shared = shared(1.0);
        // 250 ms a callback, past the fade's slew each time
        let mut data = vec![0.0; 24_000];
        let mut play = |at: Option<Instant>| {
            let mut out = shared.output.lock().unwrap();
            out.sleep_at = at;
            out.samples = vec![1.0; 24_000].into();
            drop(out);
            fill(&shared, &mut data, 48_000);
            data[23_999]
        };
        assert!(
            (play(Some(Instant::now() + Duration::from_secs(15))) - 0.25).abs() < 0.01,
            "half way down"
        );
        assert!(
            (play(Some(Instant::now() + SLEEP_FADE)) - 1.0).abs() < 0.01,
            "at the start of the fade"
        );
        assert_eq!(
            play(Some(Instant::now() + Duration::from_secs(300))),
            1.0,
            "not yet"
        );
        assert_eq!(play(Some(Instant::now())), 0.0, "due");
        assert_eq!(play(None), 1.0);
        assert_eq!(f32::from_bits(shared.volume.load(Ordering::Relaxed)), 1.0);
    }

    #[test]
    fn a_reverb_rings_on_past_the_music_and_out_over_a_pause() {
        // A rate whose pause fade steps are exact in binary.
        const RATE: u32 = 40_960;
        let shared = shared(1.0);
        {
            let mut out = shared.output.lock().unwrap();
            out.reverb.prepare(RATE, 2);
            let built = reverb::lines(RATE, 2);
            assert!(out.reverb.set(crate::audio::Reverb::Room, built).is_empty());
            out.samples = vec![0.5; 4_096].into();
        }
        let mut data = vec![0.0; 8_192];
        fill(&shared, &mut data, RATE);
        assert!(
            data[4_096..].iter().any(|&s| s != 0.0),
            "rings past the music"
        );

        shared.output.lock().unwrap().samples = vec![0.5; 40_960].into();
        fill(&shared, &mut data, RATE);
        shared.paused.store(true, Ordering::Relaxed);
        // The music fades out over two, ringing on, then the reverb ramps out.
        fill(&shared, &mut data, RATE);
        fill(&shared, &mut data, RATE);
        assert!(data[8_190] != 0.0, "rings on past the fade");
        fill(&shared, &mut data, RATE);
        assert!(data[0] != 0.0 && data[8_190..] == [0.0; 2], "ramped out");
        fill(&shared, &mut data, RATE);
        assert!(data.iter().all(|&s| s == 0.0), "then silent");
        let out = shared.output.lock().unwrap();
        assert_eq!(
            out.samples.len(),
            40_960 - 3 * 8_192,
            "drained only while fading"
        );
        assert!(out.reverb.rests(true, false));
    }

    #[test]
    fn balance_and_mono_shape_the_reverb_too() {
        let shared = shared(1.0);
        {
            let mut out = shared.output.lock().unwrap();
            out.reverb.prepare(48_000, 2);
            let built = reverb::lines(48_000, 2);
            assert!(out.reverb.set(crate::audio::Reverb::Hall, built).is_empty());
            out.stereo.balance = -1.0;
            out.samples = (0..9_600).map(|i| (i as f32 * 0.3).sin() * 0.5).collect();
        }
        let mut data = vec![0.0; 19_200];
        fill(&shared, &mut data, 48_000);
        // Past the balance's 50 ms ramp.
        let mut right = data[4_801..].iter().step_by(2);
        assert!(right.all(|&s| s == 0.0), "the right silent, tail and all");
        assert!(data[9_600..].iter().any(|&s| s != 0.0), "the left rings on");

        {
            let mut out = shared.output.lock().unwrap();
            (out.stereo.balance, out.stereo.mono) = (0.0, true);
        }
        fill(&shared, &mut data, 48_000);
        // Past the ramp from balance to mono.
        let sides = data[4_800..].as_chunks::<2>().0;
        assert!(sides.iter().any(|[l, _]| *l != 0.0), "still ringing");
        assert!(sides.iter().all(|[l, r]| (l - r).abs() < 1e-6), "one sound");
    }

    #[test]
    fn keeps_song_time_through_a_stretch_ramp_and_after() {
        let mut out = output();
        let curve = Stretch::new(&[(0.0, 1.0), (48_000.0, 1.04)]).unwrap();
        out.warp = Some(Warp {
            from: 48_000,
            until: 96_000,
            curve: curve.clone(),
        });
        out.played(48_000);
        assert_eq!(out.position(), 31.0, "at speed before it");
        out.played(24_000);
        // Half way up the ramp, at 1.01 on average.
        assert!((out.position() - (31.0 + 0.5 * 1.01)).abs() < 1e-9);
        out.played(24_000);
        assert!((out.position() - 32.02).abs() < 1e-9, "a second at 1.02");
        assert_eq!(out.warp, None, "folded in once heard");
        out.played(48_000);
        assert!((out.position() - 33.02).abs() < 1e-9, "at speed after it");
        // Held past the ramp, it runs at the speed reached.
        assert!((curve.song_frames(96_000.0) - 48_000.0 * (1.02 + 1.04)).abs() < 1e-6);
    }

    #[test]
    fn installs_next_warp_on_switch_and_clears_on_reset() {
        let mut out = output();
        let curve = Stretch::new(&[(0.0, 1.05), (48_000.0, 1.0)]).unwrap();
        let warp = Warp {
            from: 0,
            until: 48_000,
            curve: curve.clone(),
        };
        out.warp = Some(warp.clone());
        out.reset(5.0);
        assert_eq!(
            (out.warp.clone(), out.next_warp.clone(), out.position()),
            (None, None, 5.0)
        );

        out.switch_at = Some(1_000);
        out.next_base_secs = 2.0;
        out.next_warp = Some(warp);
        assert_eq!(out.played(1_000 + 24_000), Some(0.5));
        assert_eq!(out.next_warp, None);
        assert!(out.warp.is_some());
        let expected = 2.0 + curve.song_frames(24_000.0) / 48_000.0;
        assert!((out.position() - expected).abs() < 1e-9);
        out.played(24_000);
        assert_eq!(out.warp, None, "folded into base_secs once past blend");
        let after = 2.0 + curve.song_frames(48_000.0) / 48_000.0;
        assert!((out.position() - after).abs() < 1e-9);
    }

    #[test]
    fn counts_the_queued_track_from_past_its_cut_silence() {
        let mut out = output();
        out.switch_at = Some(0);
        out.next_base_secs = 1.5;
        assert_eq!(out.played(24_000), Some(0.5));
        assert_eq!(out.position(), 2.0);
    }

    #[test]
    fn counts_from_a_loops_start_once_its_jump_is_heard() {
        let mut out = output();
        out.loop_back = Some((48_000, 3.0));
        out.switch_at = Some(96_000);
        assert_eq!(out.position_at(48_000 + 24_000), 3.5, "past the jump");
        assert_eq!(out.played(24_000), None);
        assert_eq!(out.played(48_000), None);
        assert_eq!(out.loop_back, None);
        assert_eq!((out.frames_played, out.switch_at), (24_000, Some(48_000)));
        assert_eq!(out.position(), 3.5);
    }

    #[test]
    fn suppresses_underrun_while_no_track_is_loaded() {
        let shared = shared(1.0);
        shared.output.lock().unwrap().samples.clear();
        let mut data = [0.0; 12];
        fill(&shared, &mut data, 48_000);
        assert!(
            !shared.output.lock().unwrap().underrun,
            "idle or prepared stream should not flag underrun"
        );
        shared.output.lock().unwrap().loaded = true;
        fill(&shared, &mut data, 48_000);
        assert!(
            shared.output.lock().unwrap().underrun,
            "loaded track running dry still flags underrun"
        );
        assert_eq!(
            shared.output.lock().unwrap().gain,
            0.0,
            "dry queue resets gain so recovery fades in"
        );
    }

    #[test]
    fn empty_queue_silence_fast_path_clears_buffer_and_resets_gain() {
        let shared = shared(1.0);
        {
            let mut out = shared.output.lock().unwrap();
            out.samples.clear();
            out.loaded = false;
            out.gain = 0.75;
        }
        let mut data = [0.5; 12];
        fill(&shared, &mut data, 48_000);
        assert_eq!(data, [0.0; 12]);
        let out = shared.output.lock().unwrap();
        assert_eq!(out.gain, 0.0);
        assert!(!out.underrun);
    }
}
