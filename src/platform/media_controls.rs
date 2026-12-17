// Native Windows SMTC overlay and media keys without souvlaki or WinINet.

use std::{
    ffi::c_void,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use raw_window_handle::{RawWindowHandle, WindowHandle};
use windows::{
    Foundation::{TimeSpan, TypedEventHandler},
    Media::{
        AutoRepeatModeChangeRequestedEventArgs, MediaPlaybackAutoRepeatMode, MediaPlaybackStatus,
        MediaPlaybackType, PlaybackPositionChangeRequestedEventArgs,
        ShuffleEnabledChangeRequestedEventArgs, SystemMediaTransportControls,
        SystemMediaTransportControlsButton, SystemMediaTransportControlsButtonPressedEventArgs,
        SystemMediaTransportControlsDisplayUpdater, SystemMediaTransportControlsTimelineProperties,
    },
    Storage::Streams::{DataWriter, InMemoryRandomAccessStream, RandomAccessStreamReference},
    Win32::{Foundation::HWND, System::WinRT::ISystemMediaTransportControlsInterop},
    core::{HSTRING, Ref, Result, factory},
};

use crate::queue::Repeat;

const SEEK_STEP: Duration = Duration::from_secs(10);
const TICKS_PER_SEC: f64 = 10_000_000.0;
const MAX_TIMESPAN_SECS: f64 = 1_000_000_000.0;

#[derive(Debug, Clone, Copy)]
pub enum Action {
    Play,
    Pause,
    Next,
    Previous,
    Stop,
    // Seeks relative to the current spot in seconds.
    SeekBy(f64),
    SeekTo(f64),
    Shuffle(bool),
    Repeat(Repeat),
}

// Agile WinRT thumbnail stream built off the UI thread and handed to SMTC.
#[derive(Clone)]
pub struct MediaThumbnail(RandomAccessStreamReference);

const fn assert_send<T: Send>() {}
const _: () = assert_send::<MediaThumbnail>();

// Writes cached cover bytes into an in-memory WinRT stream off the UI thread.
pub fn build_thumbnail(bytes: &[u8]) -> Option<MediaThumbnail> {
    if bytes.is_empty() || u32::try_from(bytes.len()).is_err() {
        return None;
    }
    match thumbnail_from_bytes(bytes) {
        Ok(reference) => Some(MediaThumbnail(reference)),
        Err(e) => {
            log::debug!("could not build media thumbnail: {e:?}");
            None
        }
    }
}

// Threshold in seconds below which SMTC timeline updates are skipped as drift-free.
const TIMELINE_DEDUP_SECS: f64 = 0.1;

#[derive(Clone, Copy, Debug, PartialEq)]
struct PublishedState {
    playing: Option<bool>,
    position: f64,
    at: Instant,
}

// Skips redundant COM playback/timeline calls while metadata and drift stay within tolerance.
fn should_publish_state(
    published: Option<PublishedState>,
    metadata_dirty: bool,
    playing: Option<bool>,
    clamped: f64,
    now: Instant,
) -> bool {
    if metadata_dirty {
        return true;
    }
    let Some(prev) = published else {
        return true;
    };
    if prev.playing != playing {
        return true;
    }
    let expected = if prev.playing == Some(true) {
        prev.position + now.saturating_duration_since(prev.at).as_secs_f64()
    } else {
        prev.position
    };
    (expected - clamped).abs() >= TIMELINE_DEDUP_SECS
}

pub struct Controls {
    controls: SystemMediaTransportControls,
    display_updater: SystemMediaTransportControlsDisplayUpdater,
    timeline: SystemMediaTransportControlsTimelineProperties,
    end: TimeSpan,
    pos: TimeSpan,
    button_token: i64,
    position_token: i64,
    // None when Windows refused the handler. That control's state is then never set,
    // as setting it would show a control that does nothing.
    shuffle_token: Option<i64>,
    repeat_token: Option<i64>,
    // What Windows was last told, even if it failed, so unchanged modes cost no COM calls.
    modes: Option<(bool, Repeat)>,
    // Tracks pending display_updater.Update() calls coalesced across a single UI turn.
    display_dirty: bool,
    // Forces the next set_state call through after metadata or thumbnail changes.
    metadata_dirty: bool,
    published: Option<PublishedState>,
}

impl Controls {
    pub fn new(
        handle: WindowHandle<'_>,
        on_action: impl Fn(Action) + Send + 'static,
    ) -> Option<Self> {
        let RawWindowHandle::Win32(win32) = handle.as_raw() else {
            return None;
        };
        let hwnd = HWND(win32.hwnd.get() as *mut c_void);
        Self::init(hwnd, on_action)
            .map_err(|e| log::warn!("media controls unavailable: {e:?}"))
            .ok()
    }

    fn init(hwnd: HWND, on_action: impl Fn(Action) + Send + 'static) -> Result<Self> {
        let interop: ISystemMediaTransportControlsInterop =
            factory::<SystemMediaTransportControls, ISystemMediaTransportControlsInterop>()?;
        // SAFETY: hwnd comes from a borrowed WindowHandle so the window stays live during the call.
        let controls: SystemMediaTransportControls = unsafe { interop.GetForWindow(hwnd) }?;
        let display_updater = controls.DisplayUpdater()?;
        let timeline = SystemMediaTransportControlsTimelineProperties::new()?;

        controls.SetIsEnabled(true)?;
        controls.SetIsPlayEnabled(true)?;
        controls.SetIsPauseEnabled(true)?;
        controls.SetIsStopEnabled(true)?;
        controls.SetIsNextEnabled(true)?;
        controls.SetIsPreviousEnabled(true)?;
        controls.SetIsFastForwardEnabled(true)?;
        controls.SetIsRewindEnabled(true)?;
        display_updater.SetType(MediaPlaybackType::Music)?;

        let on_action = Arc::new(Mutex::new(on_action));
        let button_handler: TypedEventHandler<
            SystemMediaTransportControls,
            SystemMediaTransportControlsButtonPressedEventArgs,
        > = TypedEventHandler::new({
            let on_action = Arc::clone(&on_action);
            move |_, args: Ref<'_, SystemMediaTransportControlsButtonPressedEventArgs>| {
                let Some(args) = args.as_ref() else {
                    return Ok(());
                };
                let action = match args.Button()? {
                    SystemMediaTransportControlsButton::Play => Action::Play,
                    SystemMediaTransportControlsButton::Pause => Action::Pause,
                    SystemMediaTransportControlsButton::Stop => Action::Stop,
                    SystemMediaTransportControlsButton::Next => Action::Next,
                    SystemMediaTransportControlsButton::Previous => Action::Previous,
                    SystemMediaTransportControlsButton::FastForward => {
                        Action::SeekBy(SEEK_STEP.as_secs_f64())
                    }
                    SystemMediaTransportControlsButton::Rewind => {
                        Action::SeekBy(-SEEK_STEP.as_secs_f64())
                    }
                    _ => return Ok(()),
                };
                (on_action.lock().unwrap_or_else(PoisonError::into_inner))(action);
                Ok(())
            }
        });
        let button_token = controls.ButtonPressed(&button_handler)?;
        // From here a failed registration drops `this`, which unhooks what was registered.
        let mut this = Self {
            controls,
            display_updater,
            timeline,
            end: TimeSpan::default(),
            pos: TimeSpan::default(),
            button_token,
            position_token: 0,
            shuffle_token: None,
            repeat_token: None,
            modes: None,
            display_dirty: false,
            metadata_dirty: false,
            published: None,
        };

        let position_handler: TypedEventHandler<
            SystemMediaTransportControls,
            PlaybackPositionChangeRequestedEventArgs,
        > = TypedEventHandler::new({
            let on_action = Arc::clone(&on_action);
            move |_, args: Ref<'_, PlaybackPositionChangeRequestedEventArgs>| {
                let Some(args) = args.as_ref() else {
                    return Ok(());
                };
                let secs = args.RequestedPlaybackPosition()?.Duration.max(0) as f64 / TICKS_PER_SEC;
                (on_action.lock().unwrap_or_else(PoisonError::into_inner))(Action::SeekTo(secs));
                Ok(())
            }
        });
        this.position_token = this
            .controls
            .PlaybackPositionChangeRequested(&position_handler)?;

        // Having these handlers is what turns on the shuffle and repeat controls.
        let shuffle_handler: TypedEventHandler<
            SystemMediaTransportControls,
            ShuffleEnabledChangeRequestedEventArgs,
        > = TypedEventHandler::new({
            let on_action = Arc::clone(&on_action);
            move |_, args: Ref<'_, ShuffleEnabledChangeRequestedEventArgs>| {
                if let Some(args) = args.as_ref() {
                    let on = args.RequestedShuffleEnabled()?;
                    (on_action.lock().unwrap_or_else(PoisonError::into_inner))(Action::Shuffle(on));
                }
                Ok(())
            }
        });
        this.shuffle_token = (this
            .controls
            .ShuffleEnabledChangeRequested(&shuffle_handler))
        .inspect_err(|e| log::warn!("media shuffle control unavailable: {e:?}"))
        .ok();

        let repeat_handler: TypedEventHandler<
            SystemMediaTransportControls,
            AutoRepeatModeChangeRequestedEventArgs,
        > = TypedEventHandler::new(
            move |_, args: Ref<'_, AutoRepeatModeChangeRequestedEventArgs>| {
                if let Some(args) = args.as_ref()
                    && let Some(repeat) = repeat_from(args.RequestedAutoRepeatMode()?)
                {
                    (on_action.lock().unwrap_or_else(PoisonError::into_inner))(Action::Repeat(
                        repeat,
                    ));
                }
                Ok(())
            },
        );
        this.repeat_token = (this.controls.AutoRepeatModeChangeRequested(&repeat_handler))
            .inspect_err(|e| log::warn!("media repeat control unavailable: {e:?}"))
            .ok();
        Ok(this)
    }

    /// Shows Lily's shuffle and repeat, telling Windows only when they changed.
    pub fn set_modes(&mut self, shuffle: bool, repeat: Repeat) {
        if self.modes.replace((shuffle, repeat)) == Some((shuffle, repeat)) {
            return;
        }
        // Each on its own, so one failing never keeps the other stale.
        if self.shuffle_token.is_some()
            && let Err(e) = self.controls.SetShuffleEnabled(shuffle)
        {
            log::debug!("could not update media shuffle: {e:?}");
        }
        if self.repeat_token.is_some()
            && let Err(e) = self.controls.SetAutoRepeatMode(repeat_mode(repeat))
        {
            log::debug!("could not update media repeat: {e:?}");
        }
    }

    // Stages track text on SMTC; call `flush_display` once per UI turn to commit.
    pub fn set_track(
        &mut self,
        title: &str,
        artist: &str,
        album: &str,
        clear_thumb: bool,
        duration: f64,
    ) {
        if let Err(e) = self.update_track(title, artist, album, clear_thumb, duration) {
            log::debug!("could not update media metadata: {e:?}");
        }
    }

    fn update_track(
        &mut self,
        title: &str,
        artist: &str,
        album: &str,
        clear_thumb: bool,
        duration: f64,
    ) -> Result<()> {
        self.display_updater.SetType(MediaPlaybackType::Music)?;
        let properties = self.display_updater.MusicProperties()?;
        properties.SetTitle(&HSTRING::from(title))?;
        properties.SetArtist(&HSTRING::from(artist))?;
        properties.SetAlbumTitle(&HSTRING::from(album))?;
        if clear_thumb {
            self.display_updater.SetThumbnail(None)?;
        }
        self.display_dirty = true;
        self.metadata_dirty = true;
        self.published = None;

        let zero = TimeSpan::default();
        self.end = to_timespan(duration);
        self.pos = if clear_thumb || self.end.Duration == 0 {
            zero
        } else {
            TimeSpan {
                Duration: self.pos.Duration.min(self.end.Duration),
            }
        };
        self.timeline.SetStartTime(zero)?;
        self.timeline.SetMinSeekTime(zero)?;
        self.timeline.SetEndTime(self.end)?;
        self.timeline.SetMaxSeekTime(self.end)?;
        self.timeline.SetPosition(self.pos)?;
        self.controls.UpdateTimelineProperties(&self.timeline)?;
        Ok(())
    }

    // Stages cover art on SMTC; call `flush_display` once per UI turn to commit.
    pub fn set_thumbnail(&mut self, thumb: Option<&MediaThumbnail>) {
        if let Err(e) = self.update_thumbnail(thumb) {
            log::debug!("could not update media thumbnail: {e:?}");
        }
    }

    fn update_thumbnail(&mut self, thumb: Option<&MediaThumbnail>) -> Result<()> {
        self.display_updater.SetThumbnail(thumb.map(|t| &t.0))?;
        self.display_dirty = true;
        self.metadata_dirty = true;
        Ok(())
    }

    // Commits any staged metadata or thumbnail changes with a single WinRT Update call.
    pub fn flush_display(&mut self) {
        if !self.display_dirty {
            return;
        }
        self.display_dirty = false;
        if let Err(e) = self.display_updater.Update() {
            log::debug!("could not flush media metadata: {e:?}");
        }
    }

    // Clears SMTC metadata and sets Closed state when returning to an empty queue.
    pub fn clear(&mut self) {
        self.display_dirty = false;
        self.metadata_dirty = false;
        self.published = None;
        let zero = TimeSpan::default();
        self.end = zero;
        self.pos = zero;
        if let Err(e) = self.clear_inner(zero) {
            log::debug!("could not clear media controls: {e:?}");
        }
    }

    fn clear_inner(&mut self, zero: TimeSpan) -> Result<()> {
        self.display_updater.ClearAll()?;
        self.display_updater.Update()?;
        self.controls
            .SetPlaybackStatus(MediaPlaybackStatus::Closed)?;
        self.timeline.SetStartTime(zero)?;
        self.timeline.SetMinSeekTime(zero)?;
        self.timeline.SetEndTime(zero)?;
        self.timeline.SetMaxSeekTime(zero)?;
        self.timeline.SetPosition(zero)?;
        self.controls.UpdateTimelineProperties(&self.timeline)?;
        Ok(())
    }

    // None marks playback stopped.
    pub fn set_state(&mut self, playing: Option<bool>, position: f64) {
        if let Err(e) = self.update_state(playing, position) {
            log::debug!("could not update media playback: {e:?}");
        }
    }

    fn update_state(&mut self, playing: Option<bool>, position: f64) -> Result<()> {
        let pos = if playing.is_some() && self.end.Duration > 0 {
            TimeSpan {
                Duration: to_timespan(position).Duration.min(self.end.Duration),
            }
        } else {
            TimeSpan::default()
        };
        let clamped = pos.Duration as f64 / TICKS_PER_SEC;
        let now = Instant::now();
        if !should_publish_state(self.published, self.metadata_dirty, playing, clamped, now) {
            return Ok(());
        }
        let status = match playing {
            None => MediaPlaybackStatus::Stopped,
            Some(true) => MediaPlaybackStatus::Playing,
            Some(false) => MediaPlaybackStatus::Paused,
        };
        self.controls.SetPlaybackStatus(status)?;
        self.pos = pos;
        self.timeline.SetPosition(pos)?;
        self.controls.UpdateTimelineProperties(&self.timeline)?;
        self.metadata_dirty = false;
        self.published = Some(PublishedState {
            playing,
            position: clamped,
            at: now,
        });
        Ok(())
    }
}

impl Drop for Controls {
    fn drop(&mut self) {
        let _ = self.controls.RemoveButtonPressed(self.button_token);
        let _ = self
            .controls
            .RemovePlaybackPositionChangeRequested(self.position_token);
        if let Some(token) = self.shuffle_token {
            let _ = self.controls.RemoveShuffleEnabledChangeRequested(token);
        }
        if let Some(token) = self.repeat_token {
            let _ = self.controls.RemoveAutoRepeatModeChangeRequested(token);
        }
        let _ = self.controls.SetIsEnabled(false);
    }
}

// Lily's repeat-all is Windows' List and repeat-one its Track.
fn repeat_mode(repeat: Repeat) -> MediaPlaybackAutoRepeatMode {
    match repeat {
        Repeat::Off => MediaPlaybackAutoRepeatMode::None,
        Repeat::All => MediaPlaybackAutoRepeatMode::List,
        Repeat::One => MediaPlaybackAutoRepeatMode::Track,
    }
}

fn repeat_from(mode: MediaPlaybackAutoRepeatMode) -> Option<Repeat> {
    [Repeat::Off, Repeat::All, Repeat::One]
        .into_iter()
        .find(|&repeat| repeat_mode(repeat) == mode)
}

// Writes cached cover bytes into an in-memory WinRT stream so Windows never fetches URLs.
fn thumbnail_from_bytes(bytes: &[u8]) -> Result<RandomAccessStreamReference> {
    let stream = InMemoryRandomAccessStream::new()?;
    let writer = DataWriter::CreateDataWriter(&stream)?;
    writer.WriteBytes(bytes)?;
    let _ = writer.StoreAsync()?.join()?;
    let _ = writer.DetachStream()?;
    stream.Seek(0)?;
    RandomAccessStreamReference::CreateFromStream(&stream)
}

fn to_timespan(secs: f64) -> TimeSpan {
    if secs.is_finite() && secs > 0.0 {
        TimeSpan::from(Duration::from_secs_f64(secs.min(MAX_TIMESPAN_SECS)))
    } else {
        TimeSpan::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeat_maps_both_ways() {
        for (repeat, mode) in [
            (Repeat::Off, MediaPlaybackAutoRepeatMode::None),
            (Repeat::All, MediaPlaybackAutoRepeatMode::List),
            (Repeat::One, MediaPlaybackAutoRepeatMode::Track),
        ] {
            assert_eq!(repeat_mode(repeat), mode);
            assert_eq!(repeat_from(mode), Some(repeat));
        }
        // Windows numbers them None, Track, List, unlike Lily's Off, All, One.
        assert_ne!(repeat_mode(Repeat::All).0, Repeat::All.index());
        assert_eq!(repeat_from(MediaPlaybackAutoRepeatMode(7)), None);
    }

    #[test]
    fn skips_redundant_smtc_state_updates_within_drift_tolerance() {
        let t0 = Instant::now();
        // First publish always goes through.
        assert!(should_publish_state(None, false, Some(true), 10.0, t0));
        let playing = Some(PublishedState {
            playing: Some(true),
            position: 10.0,
            at: t0,
        });
        // Within 100 ms of expected playing position is skipped when metadata is clean.
        let t1 = t0 + Duration::from_secs(2);
        assert!(!should_publish_state(playing, false, Some(true), 12.0, t1));
        assert!(!should_publish_state(playing, false, Some(true), 12.05, t1));
        // Drift past 100 ms, a dirty metadata flag, or a status flip publishes immediately.
        assert!(should_publish_state(playing, false, Some(true), 12.15, t1));
        assert!(should_publish_state(playing, true, Some(true), 12.0, t1));
        assert!(should_publish_state(playing, false, Some(false), 12.0, t1));
        assert!(should_publish_state(playing, false, None, 0.0, t1));

        // Paused state expects position to stand still rather than advance with wall time.
        let paused = Some(PublishedState {
            playing: Some(false),
            position: 30.0,
            at: t0,
        });
        assert!(!should_publish_state(paused, false, Some(false), 30.0, t1));
        assert!(should_publish_state(paused, false, Some(false), 30.2, t1));
        assert!(should_publish_state(paused, false, Some(true), 30.0, t1));
    }
}
