//! Lyric cards and looping videos over the artwork's colours, plus the shared
//! drawing and saving every card uses; Lily sends them nowhere.

use std::{
    cell::{Cell, RefCell},
    io::{self, BufWriter, Write},
    ops::{Range, RangeInclusive},
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{SyncSender, TrySendError},
    },
    time::{Duration, Instant},
};

use image::{
    ExtendedColorType, ImageEncoder,
    codecs::png::{CompressionType, FilterType, PngEncoder},
};
use slint::{
    Color, ComponentHandle, Image, Model, ModelRc, PhysicalSize, Rgba8Pixel, SharedPixelBuffer,
    SharedString, Timer, TimerMode, VecModel, platform::WindowEvent,
};

use super::super::{App, window};
use super::lyric_video::{self, VideoError, VideoFrame};
use crate::{
    LyricCardWindow, LyricShare, LyricWord, Theme,
    api::Lyrics,
    i18n::{self, tr},
    images,
    platform::{
        file_dialog::{self, Pick},
        romanise,
    },
    settings,
};

/// The picture's pixels to the card's points: 1080×1350 (Card) or 1080×1920 (Story).
const SCALE: f32 = 3.0;
const CARD_SIZE: PhysicalSize = PhysicalSize::new(1080, 1350);
const STORY_SIZE: PhysicalSize = PhysicalSize::new(1080, 1920);
const FOOTER_COVER_MIN_PX: u32 = 132;
const PREVIEW_FRAME: Duration = Duration::from_millis(33);
const EXPORT_STEP: Duration = Duration::from_millis(1);
/// Tick while the encoder catches up, so a full channel doesn't spin the UI thread.
const EXPORT_WAIT: Duration = Duration::from_millis(15);
const FALLBACK_SURFACE: Color = Color::from_rgb_u8(0x12, 0x12, 0x12);

pub(in crate::app) type Picture = SharedPixelBuffer<Rgba8Pixel>;

/// Live preview timer and active video export state for the lyric share dialog.
#[derive(Default)]
pub(in crate::app) struct ShareState {
    clip: RefCell<Option<Range<f64>>>,
    preview_started: Cell<Option<Instant>>,
    preview_timer: Timer,
    export: RefCell<Option<VideoExport>>,
    export_timer: Timer,
    look_generation: Cell<u64>,
}

struct VideoExport {
    card: Option<LyricCardWindow>,
    clip_start: f64,
    next_frame: u32,
    total_frames: u32,
    /// Sorted, merged word timing intervals `(start, end)` so static gaps skip snapshots.
    word_spans: Vec<(f32, f32)>,
    last_t: f32,
    pending: Option<VideoFrame>,
    sender: Option<SyncSender<VideoFrame>>,
    cancel: Arc<AtomicBool>,
}

impl App {
    /// Toggles panel line-picking mode starting on the current line.
    pub(in crate::app) fn toggle_lyric_picking(&self) {
        let ui = self.ui();
        let share = ui.global::<LyricShare>();
        if share.get_open() {
            return;
        }
        if share.get_picking() {
            self.cancel_lyric_picking();
            return;
        }
        let start = {
            let state = self.state.borrow();
            let panel = &state.lyrics;
            let current_song = state
                .queue
                .current()
                .is_some_and(|t| panel.shown_song() == Some(&t.id));
            if !current_song {
                return;
            }
            let current = usize::try_from(ui.get_lyrics_current()).ok();
            panel.shown.pick_start(current)
        };
        let Some(start) = start else {
            return;
        };
        share.set_pick_first(start as i32);
        share.set_pick_last(start as i32);
        share.set_pick_count(1);
        share.set_picking(true);
    }

    /// Exits panel line-picking mode cleanly.
    pub(in crate::app) fn cancel_lyric_picking(&self) {
        let ui = self.ui();
        let share = ui.global::<LyricShare>();
        if !share.get_picking() {
            return;
        }
        share.set_picking(false);
        share.set_pick_first(-1);
        share.set_pick_last(-1);
        share.set_pick_count(0);
    }

    /// Updates the picked run in original lyrics indices, skipping breaks.
    pub(in crate::app) fn pick_lyric_line(&self, index: i32) {
        let ui = self.ui();
        let share = ui.global::<LyricShare>();
        if !share.get_picking() {
            return;
        }
        let (Ok(index), Ok(first), Ok(last)) = (
            usize::try_from(index),
            usize::try_from(share.get_pick_first()),
            usize::try_from(share.get_pick_last()),
        ) else {
            return;
        };
        let (next, count) = {
            let state = self.state.borrow();
            let shown = &state.lyrics.shown;
            let next = shown.picking(index, first..=last);
            let count = picked_count(shown, next.clone());
            (next, count)
        };
        share.set_pick_first(*next.start() as i32);
        share.set_pick_last(*next.end() as i32);
        share.set_pick_count(count as i32);
    }

    /// Snapshots the picked lines, timing clip and artwork look, then opens the share dialog.
    pub(in crate::app) fn share_lyrics(self: &Rc<Self>) {
        let ui = self.ui();
        let share = ui.global::<LyricShare>();
        let (Ok(first), Ok(last)) = (
            usize::try_from(share.get_pick_first()),
            usize::try_from(share.get_pick_last()),
        ) else {
            self.cancel_lyric_picking();
            return;
        };
        self.cancel_lyric_picking();

        let snapshot = {
            let state = self.state.borrow();
            let panel = &state.lyrics;
            let Some(track) = (state.queue.current()).filter(|t| panel.shown_song() == Some(&t.id))
            else {
                return;
            };
            let run = first..=last;
            let synced = panel.shown.is_synced();
            let picked_indices: Vec<usize> = panel
                .shown
                .pickable()
                .into_iter()
                .filter(|i| run.contains(i))
                .collect();
            if picked_indices.is_empty() {
                return;
            }
            let lines: Vec<SharedString> = picked_indices
                .iter()
                .map(|&i| panel.shown.lines[i].as_str().into())
                .collect();
            let words: Vec<ModelRc<LyricWord>> = picked_indices
                .iter()
                .map(|&i| {
                    let line = &panel.shown.lines[i];
                    // Whole, as the panel shows a right-to-left line.
                    if !synced || romanise::right_to_left(line) {
                        return ModelRc::default();
                    }
                    let timed = panel.shown.timed_words(i);
                    ModelRc::new(VecModel::from_iter(timed.into_iter().map(|w| LyricWord {
                        text: w.text(line).into(),
                        start: w.start,
                        end: w.end,
                    })))
                })
                .collect();
            let clip = panel.shown.clip(run);
            (lines, words, clip, track.id.clone(), track.thumb.clone())
        };
        let (lines, words, clip, id, thumb) = snapshot;

        self.lyric_share_closing();
        share.set_title(ui.get_np_title());
        share.set_artists(ui.get_np_artists());
        share.set_picked(ModelRc::new(VecModel::from(lines)));
        share.set_picked_words(ModelRc::new(VecModel::from(words)));

        // Reuse full cover or 192 px card art, showing tiny player art while upgrading if needed.
        let np_cover = ui.get_np_cover();
        let np_art = ui.get_np_art();
        let cached_card = thumb
            .as_deref()
            .and_then(|url| images::cached(url, images::COMPACT_CARD));
        let cover = if np_cover.size().width > 0 {
            np_cover
        } else if let Some(card) = cached_card {
            card
        } else if np_art.size().width > 0 {
            np_art.clone()
        } else {
            Image::default()
        };
        let cover_sharp = cover.size().width >= FOOTER_COVER_MIN_PX;
        share.set_cover(cover.clone());

        // Populate Glow, Frost and Solid from cached artwork colours or decoded pixels.
        let cached_accent = thumb
            .as_deref()
            .and_then(|url| images::accent(url, images::PLAYER));
        let np_backdrop = ui.get_np_backdrop();
        // Frost blurs to 64×64 off-thread, preferring tiny `np_art` when available.
        let frost_source = if np_art.size().width > 0 {
            &np_art
        } else {
            &cover
        };
        self.apply_look(id.clone(), cached_accent, &np_backdrop, frost_source);

        let has_clip = clip.is_some();
        share.set_has_clip(has_clip);
        share.set_format(if has_clip { 0 } else { 1 });
        share.set_style(0);
        share.set_shape(0);
        share.set_show_brand(true);
        share.set_saving(false);
        share.set_preview_time(clip.as_ref().map_or(0.0, |c| c.start as f32));
        *self.lyric_share.clip.borrow_mut() = clip;
        share.set_open(true);
        self.sync_lyric_preview();

        if cover_sharp || thumb.is_none() {
            return;
        }
        let fallback_id = id.clone();
        let wanted =
            move |app: &Rc<Self>| app.ui().global::<LyricShare>().get_open() && app.is_current(&id);
        self.load_image_while(
            thumb,
            images::COMPACT_CARD,
            wanted.clone(),
            move |app, image| {
                if wanted(app) {
                    let ui = app.ui();
                    let share = ui.global::<LyricShare>();
                    share.set_cover(image.clone());
                    if !share.get_has_look() {
                        app.apply_look(fallback_id, None, &Image::default(), &image);
                    }
                }
            },
        );
    }

    pub(in crate::app) fn set_lyric_share_format(self: &Rc<Self>, format: i32) {
        let ui = self.ui();
        let share = ui.global::<LyricShare>();
        if share.get_saving() {
            return;
        }
        let format = if share.get_has_clip() && format == 0 {
            0
        } else {
            1
        };
        share.set_format(format);
        self.sync_lyric_preview();
    }

    pub(in crate::app) fn save_lyric_card(self: &Rc<Self>) {
        let ui = self.ui();
        let share = ui.global::<LyricShare>();
        if share.get_saving() {
            return;
        }
        let video = share.get_has_clip() && share.get_format() == 0;
        let name = file_name(&share.get_title(), video);
        if video {
            self.pick(
                Pick::Save(name),
                |path| path,
                move |app, path| {
                    app.export_lyric_video(path);
                },
            );
        } else {
            self.save_card(name, Self::lyric_card);
        }
    }

    pub(in crate::app) fn copy_lyric_card(self: &Rc<Self>) {
        let ui = self.ui();
        let share = ui.global::<LyricShare>();
        if share.get_saving() {
            return;
        }
        self.copy_card(self.lyric_card());
    }

    /// Saves the picture `card` draws once a place is picked, so a cancel
    /// costs nothing.
    pub(in crate::app) fn save_card(
        self: &Rc<Self>,
        name: String,
        card: fn(&Rc<Self>) -> Option<Picture>,
    ) {
        self.pick(
            Pick::Save(name),
            |path| path,
            move |app, path| {
                let save = move |picture: &Picture| {
                    settings::write_atomic_parts(&path, |file| {
                        let mut out = BufWriter::new(file);
                        png(picture, &mut out)?;
                        out.flush()
                    })
                    .map_err(|e| e.to_string())
                };
                app.send_card(
                    card(app),
                    save,
                    tr!("Picture saved"),
                    tr!("Couldn't save the picture: {}"),
                );
            },
        );
    }

    pub(in crate::app) fn copy_card(self: &Rc<Self>, picture: Option<Picture>) {
        self.send_card(
            picture,
            copy,
            tr!("Picture copied"),
            tr!("Couldn't copy the picture: {}"),
        );
    }

    /// Hands the picture to `send` off the UI thread; `failed` is filled
    /// with the error.
    fn send_card(
        self: &Rc<Self>,
        picture: Option<Picture>,
        send: impl FnOnce(&Picture) -> Result<(), String> + Send + 'static,
        done: &'static str,
        failed: &'static str,
    ) {
        let Some(picture) = picture else {
            return;
        };
        let sending = async move {
            (tokio::task::spawn_blocking(move || send(&picture)).await)
                .map_err(|e| e.to_string())?
        };
        self.spawn(sending, move |app, sent| match sent {
            Ok(()) => app.toast(done),
            Err(e) => app.toast(i18n::fill(failed, None, &[&e])),
        });
    }

    /// Stops the preview timer and cancels any active export as soon as the dialog closes.
    pub(in crate::app) fn lyric_share_closing(&self) {
        self.lyric_share
            .look_generation
            .set(self.lyric_share.look_generation.get().wrapping_add(1));
        self.stop_lyric_preview();
        self.lyric_share.export_timer.stop();
        if let Some(export) = self.lyric_share.export.borrow_mut().take() {
            export.cancel.store(true, Ordering::Release);
        }
        self.ui().global::<LyricShare>().set_saving(false);
    }

    /// Lets go of the card's lines and artwork once it has faded out.
    pub(in crate::app) fn lyric_share_closed(&self) {
        let ui = self.ui();
        let share = ui.global::<LyricShare>();
        // Reopened before the previous close animation finished.
        if share.get_open() {
            return;
        }
        self.lyric_share_closing();
        *self.lyric_share.clip.borrow_mut() = None;
        share.set_picked(ModelRc::default());
        share.set_picked_words(ModelRc::default());
        share.set_cover(Image::default());
        share.set_backdrop(Image::default());
        share.set_frosted(Image::default());
        share.set_has_look(false);
        share.set_has_clip(false);
    }

    /// Stops the 30 fps lyric preview timer while the window is hidden or minimised.
    pub(in crate::app) fn stop_lyric_preview(&self) {
        self.lyric_share.preview_timer.stop();
        self.lyric_share.preview_started.set(None);
    }

    /// Runs or pauses the 30 fps looping preview timer based on dialog state.
    pub(in crate::app) fn sync_lyric_preview(self: &Rc<Self>) {
        let ui = self.ui();
        let share = ui.global::<LyricShare>();
        let running = share.get_open()
            && share.get_has_clip()
            && share.get_format() == 0
            && !share.get_saving()
            && window::is_shown(&ui);
        let clip = self.lyric_share.clip.borrow().clone();
        let Some(clip) = clip.filter(|_| running) else {
            self.stop_lyric_preview();
            return;
        };
        self.lyric_share.preview_started.set(Some(Instant::now()));
        share.set_preview_time(clip.start as f32);
        let weak = Rc::downgrade(self);
        self.lyric_share
            .preview_timer
            .start(TimerMode::Repeated, PREVIEW_FRAME, move || {
                if let Some(app) = weak.upgrade() {
                    app.tick_lyric_preview();
                }
            });
    }

    fn tick_lyric_preview(&self) {
        let ui = self.ui();
        let share = ui.global::<LyricShare>();
        if !share.get_open() || share.get_format() != 0 || share.get_saving() {
            self.lyric_share.preview_timer.stop();
            return;
        }
        if !window::is_shown(&ui) {
            self.stop_lyric_preview();
            return;
        }
        let Some(started) = self.lyric_share.preview_started.get() else {
            return;
        };
        let clip = self.lyric_share.clip.borrow();
        let Some(clip) = clip.as_ref() else {
            self.lyric_share.preview_timer.stop();
            return;
        };
        let span = (clip.end - clip.start).max(0.001);
        let played = started.elapsed().as_secs_f64() % span;
        share.set_preview_time((clip.start + played) as f32);
    }

    /// Two-layer MP4 export: snapshots `Still` once, then feeds `Lines` frames to Media Foundation.
    fn export_lyric_video(self: &Rc<Self>, path: PathBuf) {
        let ui = self.ui();
        let share = ui.global::<LyricShare>();
        // Dialog closed or another export started while the save dialog was open.
        if !share.get_open() || share.get_saving() || share.get_picked().row_count() == 0 {
            return;
        }
        let Some(clip) = self.lyric_share.clip.borrow().clone() else {
            return;
        };
        let size = shape_size(share.get_shape());
        let card = match self.prepare_lyric_window(&share, size, true) {
            Ok(card) => card,
            Err(e) => {
                log::warn!("couldn't prepare lyric video card: {e}");
                self.toast(tr!("The video couldn't be made."));
                return;
            }
        };
        card.set_layer(1);
        card.set_time(clip.start as f32);
        let still = match card.window().take_snapshot() {
            Ok(still) => still,
            Err(e) => {
                log::warn!("couldn't render lyric video still layer: {e}");
                self.toast(tr!("The video couldn't be made."));
                return;
            }
        };
        // Switch the same offscreen window to the transparent lines-only layer.
        card.set_layer(2);

        let total_frames = lyric_video::frame_count(clip.start, clip.end);
        let word_spans = collect_word_spans(&share.get_picked_words());
        let export = lyric_video::start(path, still, total_frames);
        let cancel = Arc::clone(&export.cancel);
        let done = export.done;

        share.set_saving(true);
        self.sync_lyric_preview();
        *self.lyric_share.export.borrow_mut() = Some(VideoExport {
            card: Some(card),
            clip_start: clip.start,
            next_frame: 0,
            total_frames,
            word_spans,
            last_t: clip.start as f32,
            pending: None,
            sender: Some(export.frames),
            cancel: Arc::clone(&cancel),
        });
        let weak = Rc::downgrade(self);
        self.lyric_share
            .export_timer
            .start(TimerMode::Repeated, EXPORT_STEP, move || {
                if let Some(app) = weak.upgrade() {
                    app.step_lyric_video();
                }
            });

        let app = Rc::clone(self);
        let _ = slint::spawn_local(async move {
            let outcome = done.await;
            let cancelled = cancel.load(Ordering::Acquire);
            // Only clear if this export is still the active one.
            let ours = app
                .lyric_share
                .export
                .borrow()
                .as_ref()
                .is_some_and(|e| Arc::ptr_eq(&e.cancel, &cancel));
            if ours {
                app.lyric_share.export_timer.stop();
                *app.lyric_share.export.borrow_mut() = None;
                app.ui().global::<LyricShare>().set_saving(false);
                app.sync_lyric_preview();
            }
            if cancelled {
                return;
            }
            match outcome {
                Ok(Ok(())) => app.toast(tr!("Video saved")),
                Ok(Err(VideoError::Cancelled)) => {}
                Ok(Err(VideoError::MissingMediaFoundation | VideoError::Render)) | Err(_) => {
                    app.toast(tr!("The video couldn't be made."));
                }
                Ok(Err(VideoError::Encode(e))) => {
                    log::warn!("couldn't encode lyric video: {e}");
                    app.toast(i18n::fill(tr!("Couldn't save the video: {}"), None, &[&e]));
                }
            }
        });
    }

    /// Renders up to one changed `Lines` frame per tick on the UI thread (skipping
    /// snapshots across static gaps), ticking slower while the encoder is behind.
    fn step_lyric_video(&self) {
        let timer = &self.lyric_share.export_timer;
        let mut guard = self.lyric_share.export.borrow_mut();
        let Some(export) = guard.as_mut() else {
            timer.stop();
            return;
        };
        if export.cancel.load(Ordering::Acquire) {
            timer.stop();
            *guard = None;
            return;
        }
        // A frame held back while the encoder channel was full goes first;
        // once sent, fall through to produce the next frame in the same tick.
        if let Some(pending) = export.pending.take() {
            let Some(sender) = export.sender.as_ref() else {
                export.card = None;
                timer.stop();
                return;
            };
            match sender.try_send(pending) {
                Ok(()) => {}
                Err(TrySendError::Full(frame)) => {
                    export.pending = Some(frame);
                    if timer.interval() != EXPORT_WAIT {
                        timer.set_interval(EXPORT_WAIT);
                    }
                    return;
                }
                Err(TrySendError::Disconnected(_)) => {
                    export.sender = None;
                    export.card = None;
                    timer.stop();
                    return;
                }
            }
        }
        loop {
            if export.next_frame >= export.total_frames {
                // Closing the sender tells the encoder thread to finalise and rename.
                export.sender = None;
                export.card = None;
                timer.stop();
                return;
            }
            let t = (export.clip_start + f64::from(export.next_frame) / f64::from(lyric_video::FPS))
                as f32;
            let is_repeat =
                export.next_frame > 0 && !frame_changes(&export.word_spans, export.last_t, t);
            let frame = if is_repeat {
                export.last_t = t;
                export.next_frame += 1;
                if export.next_frame >= export.total_frames {
                    export.card = None;
                }
                VideoFrame::Repeat
            } else {
                let Some(card) = export.card.as_ref() else {
                    export.sender = None;
                    timer.stop();
                    return;
                };
                card.set_time(t);
                match card.window().take_snapshot() {
                    Ok(frame) => {
                        export.last_t = t;
                        export.next_frame += 1;
                        if export.next_frame >= export.total_frames {
                            export.card = None;
                        }
                        VideoFrame::Lines(frame)
                    }
                    Err(e) => {
                        log::warn!(
                            "couldn't render lyric video frame {}: {e}",
                            export.next_frame
                        );
                        export.sender = None;
                        export.card = None;
                        timer.stop();
                        return;
                    }
                }
            };
            let Some(sender) = export.sender.as_ref() else {
                export.card = None;
                timer.stop();
                return;
            };
            match sender.try_send(frame) {
                Ok(()) => {
                    if timer.interval() != EXPORT_STEP {
                        timer.set_interval(EXPORT_STEP);
                    }
                    if !is_repeat {
                        return;
                    }
                }
                Err(TrySendError::Full(frame)) => {
                    export.pending = Some(frame);
                    if timer.interval() != EXPORT_WAIT {
                        timer.set_interval(EXPORT_WAIT);
                    }
                    return;
                }
                Err(TrySendError::Disconnected(_)) => {
                    export.sender = None;
                    export.card = None;
                    timer.stop();
                    return;
                }
            }
        }
    }

    /// Configures an offscreen `LyricCardWindow` with the open dialog's settings.
    fn prepare_lyric_window(
        &self,
        share: &LyricShare,
        size: PhysicalSize,
        timed: bool,
    ) -> Result<LyricCardWindow, String> {
        let card = LyricCardWindow::new().map_err(|e| e.to_string())?;
        card.global::<Theme>()
            .set_accent(self.ui().global::<Theme>().get_accent());
        card.set_song(share.get_title());
        card.set_artists(share.get_artists());
        card.set_lines(share.get_picked());
        card.set_words(share.get_picked_words());
        card.set_cover(share.get_cover());
        card.set_backdrop(share.get_backdrop());
        card.set_frosted(share.get_frosted());
        card.set_frost_scrim(share.get_frost_scrim());
        card.set_solid_colour(share.get_solid_colour());
        card.set_has_look(share.get_has_look());
        card.set_style(share.get_style());
        card.set_shape(share.get_shape());
        card.set_show_brand(share.get_show_brand());
        card.set_timed(timed);
        card.set_layer(0);
        let window = card.window();
        window.dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: SCALE,
        });
        window.set_size(size);
        Ok(card)
    }

    /// The static card as currently styled and shaped (Image mode).
    fn lyric_card(self: &Rc<Self>) -> Option<Picture> {
        let ui = self.ui();
        let share = ui.global::<LyricShare>();
        // Gone while the save dialog was open.
        if !share.get_open() || share.get_picked().row_count() == 0 {
            return None;
        }
        let size = shape_size(share.get_shape());
        self.prepare_lyric_window(&share, size, false)
            .and_then(|card| card.window().take_snapshot().map_err(|e| e.to_string()))
            .inspect_err(|e| {
                log::warn!("couldn't draw a card: {e}");
                self.toast(tr!("Couldn't draw the picture"));
            })
            .ok()
    }

    /// A card window `fill`ed and drawn off screen at the picture's size,
    /// never shown, and gone with its drawing once read.
    pub(in crate::app) fn draw_card<W>(
        self: &Rc<Self>,
        card: Result<W, slint::PlatformError>,
        fill: impl FnOnce(&W),
    ) -> Option<Picture>
    where
        W: ComponentHandle,
        for<'a> Theme<'a>: slint::Global<'a, W>,
    {
        let drawn = card.map_err(|e| e.to_string()).and_then(|card| {
            card.global::<Theme>()
                .set_accent(self.ui().global::<Theme>().get_accent());
            fill(&card);
            draw(&card, CARD_SIZE)
        });
        drawn
            .inspect_err(|e| {
                log::warn!("couldn't draw a card: {e}");
                self.toast(tr!("Couldn't draw the picture"));
            })
            .ok()
    }

    /// Populates Glow backdrop, Solid colour and off-thread Frost/look pixels on `LyricShare`.
    fn apply_look(
        self: &Rc<Self>,
        track_id: String,
        cached_accent: Option<Color>,
        cached_backdrop: &Image,
        artwork: &Image,
    ) {
        let ui = self.ui();
        let share = ui.global::<LyricShare>();
        let generation = self.lyric_share.look_generation.get().wrapping_add(1);
        self.lyric_share.look_generation.set(generation);
        // Artwork is stored premultiplied, so this shares the buffer, as the cache's own looks do.
        let rgba = artwork.to_rgba8_premultiplied();

        if let Some(accent) = cached_accent
            && cached_backdrop.size().width > 0
        {
            share.set_backdrop(cached_backdrop.clone());
            share.set_solid_colour(accent);
            share.set_frosted(Image::default());
            share.set_frost_scrim(0.4);
            share.set_has_look(true);
            let Some(rgba) = rgba else {
                return;
            };
            let work = self
                .rt
                .spawn_blocking(move || images::frost_from_rgba(&rgba));
            self.spawn(work, move |app, result| {
                if app.lyric_share.look_generation.get() != generation
                    || !app.ui().global::<LyricShare>().get_open()
                    || !app.is_current(&track_id)
                {
                    return;
                }
                if let Ok(Some((frosted, lum))) = result {
                    let ui = app.ui();
                    let share = ui.global::<LyricShare>();
                    share.set_frosted(Image::from_rgba8(frosted));
                    share.set_frost_scrim(images::frost_scrim(lum));
                }
            });
            return;
        }

        share.set_backdrop(Image::default());
        share.set_frosted(Image::default());
        share.set_frost_scrim(0.4);
        share.set_solid_colour(FALLBACK_SURFACE);
        share.set_has_look(false);

        let Some(rgba) = rgba else {
            return;
        };
        let work = self
            .rt
            .spawn_blocking(move || images::look_from_rgba(&rgba));
        self.spawn(work, move |app, result| {
            if app.lyric_share.look_generation.get() != generation
                || !app.ui().global::<LyricShare>().get_open()
                || !app.is_current(&track_id)
            {
                return;
            }
            if let Ok(Some((accent, backdrop, frosted, lum))) = result {
                let ui = app.ui();
                let share = ui.global::<LyricShare>();
                share.set_backdrop(Image::from_rgba8(backdrop));
                share.set_frosted(Image::from_rgba8(frosted));
                share.set_frost_scrim(images::frost_scrim(lum));
                share.set_solid_colour(accent);
                share.set_has_look(true);
            }
        });
    }
}

fn shape_size(shape: i32) -> PhysicalSize {
    if shape == 1 { STORY_SIZE } else { CARD_SIZE }
}

/// Flattens, sorts, and merges word timing spans `(start, end)` from the picked lines.
fn collect_word_spans(words: &ModelRc<ModelRc<LyricWord>>) -> Vec<(f32, f32)> {
    let mut spans = Vec::new();
    for line in words.iter() {
        for word in line.iter() {
            spans.push((word.start, word.end.max(word.start)));
        }
    }
    merge_word_spans(spans)
}

fn merge_word_spans(mut spans: Vec<(f32, f32)>) -> Vec<(f32, f32)> {
    spans.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
    let mut merged: Vec<(f32, f32)> = Vec::with_capacity(spans.len());
    for (start, end) in spans {
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            if end > last.1 {
                last.1 = end;
            }
        } else {
            merged.push((start, end));
        }
    }
    merged
}

/// True when any merged word interval overlaps `(prev_t, t]` (or crosses a zero-length word at `t`).
fn frame_changes(spans: &[(f32, f32)], prev_t: f32, t: f32) -> bool {
    let idx = spans.partition_point(|&(_, end)| end <= prev_t);
    spans.get(idx).is_some_and(|&(start, _)| start <= t)
}

fn picked_count(lyrics: &Lyrics, run: RangeInclusive<usize>) -> usize {
    lyrics
        .pickable()
        .into_iter()
        .filter(|i| run.contains(i))
        .count()
}

/// Never shown, so drawn by the CPU rather than the GPU.
fn draw(card: &impl ComponentHandle, size: PhysicalSize) -> Result<Picture, String> {
    let window = card.window();
    window.dispatch_event(WindowEvent::ScaleFactorChanged {
        scale_factor: SCALE,
    });
    window.set_size(size);
    window.take_snapshot().map_err(|e| e.to_string())
}

/// The song's title as a file's name, without what Windows won't take.
fn file_name(title: &str, video: bool) -> String {
    let ext = if video { "mp4" } else { "png" };
    format!("{}.{ext}", tr!("{} lyrics", file_dialog::file_stem(title)))
}

fn png(picture: &Picture, out: impl Write) -> io::Result<()> {
    PngEncoder::new(out)
        .write_image(
            picture.as_bytes(),
            picture.width(),
            picture.height(),
            ExtendedColorType::Rgba8,
        )
        .map_err(io::Error::other)
}

fn png_fast(picture: &Picture, out: impl Write) -> io::Result<()> {
    PngEncoder::new_with_quality(out, CompressionType::Fast, FilterType::Sub)
        .write_image(
            picture.as_bytes(),
            picture.width(),
            picture.height(),
            ExtendedColorType::Rgba8,
        )
        .map_err(io::Error::other)
}

/// As a bitmap, which every app takes, and as the PNG browsers and chat
/// apps prefer.
fn copy(picture: &Picture) -> Result<(), String> {
    let mut encoded = Vec::new();
    png_fast(picture, &mut encoded).map_err(|e| e.to_string())?;
    let bitmap = dib(picture);
    let _open = clipboard_win::Clipboard::new_attempts(10).map_err(|e| e.to_string())?;
    clipboard_win::raw::set(clipboard_win::formats::CF_DIB, &bitmap).map_err(|e| e.to_string())?;
    if let Some(format) = clipboard_win::raw::register_format("PNG") {
        clipboard_win::raw::set_without_clear(format.get(), &encoded).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// A 32-bit device-independent bitmap: its header, then the rows from the
/// bottom up in blue, green, red and alpha.
fn dib(picture: &Picture) -> Vec<u8> {
    const HEADER: u32 = 40;
    let (width, height) = (picture.width(), picture.height());
    let pixels = picture.as_slice();
    let mut dib = Vec::with_capacity(HEADER as usize + pixels.len() * 4);
    for field in [HEADER, width, height] {
        dib.extend_from_slice(&field.to_le_bytes());
    }
    // One plane of 32 bits.
    dib.extend_from_slice(&1u16.to_le_bytes());
    dib.extend_from_slice(&32u16.to_le_bytes());
    // Uncompressed, its size, no resolution, and no palette.
    for field in [0, width * height * 4, 0, 0, 0, 0] {
        dib.extend_from_slice(&field.to_le_bytes());
    }
    let body_offset = dib.len();
    dib.resize(body_offset + pixels.len() * 4, 0);
    let row_bytes = width as usize * 4;
    if row_bytes > 0 {
        for (src_row, dst_row) in pixels
            .chunks_exact(width as usize)
            .rev()
            .zip(dib[body_offset..].chunks_exact_mut(row_bytes))
        {
            for (pixel, out) in src_row.iter().zip(dst_row.as_chunks_mut::<4>().0) {
                out[0] = pixel.b;
                out[1] = pixel.g;
                out[2] = pixel.r;
                out[3] = pixel.a;
            }
        }
    }
    dib
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_lines_as_one_run_of_up_to_five() {
        assert_eq!(Lyrics::pick_run(3, 3..=3), 3..=3, "a lone line stays");
        assert_eq!(Lyrics::pick_run(4, 3..=3), 3..=4, "a neighbour joins");
        assert_eq!(Lyrics::pick_run(2, 3..=4), 2..=4);
        assert_eq!(Lyrics::pick_run(2, 2..=4), 3..=4, "an end lets go");
        assert_eq!(Lyrics::pick_run(4, 3..=4), 3..=3);
        assert_eq!(
            Lyrics::pick_run(8, 3..=7),
            4..=8,
            "the far end lets go past five"
        );
        assert_eq!(Lyrics::pick_run(2, 3..=7), 2..=6);
        assert_eq!(
            Lyrics::pick_run(5, 2..=7),
            5..=5,
            "a line inside starts afresh"
        );
        assert_eq!(Lyrics::pick_run(9, 2..=4), 9..=9);
        assert_eq!(Lyrics::pick_run(0, 1..=1), 0..=1);
    }

    #[test]
    fn panel_picking_skips_breaks_and_caps_at_five() {
        let lyrics = Lyrics::plain("One\n\nTwo\n♪\nThree\nFour\nFive\n\nSix", String::new());
        // Starts past a break on the next sung line.
        assert_eq!(lyrics.pick_start(Some(1)), Some(2));
        // Extending across a break jumps straight to the next sung line.
        let mut run = 0..=0;
        run = lyrics.picking(1, run);
        assert_eq!(run, 0..=0, "tapping a break changes nothing");
        run = lyrics.picking(2, run);
        assert_eq!(run, 0..=2);
        assert_eq!(picked_count(&lyrics, run.clone()), 2, "break not counted");
        run = lyrics.picking(4, run);
        run = lyrics.picking(5, run);
        run = lyrics.picking(6, run);
        assert_eq!(run, 0..=6);
        assert_eq!(picked_count(&lyrics, run.clone()), 5);
        // Adding a sixth sung line drops the far end across the break.
        run = lyrics.picking(8, run);
        assert_eq!(run, 2..=8);
        assert_eq!(picked_count(&lyrics, run), 5);
    }

    #[test]
    fn names_the_picture_or_video_after_the_song() {
        assert_eq!(
            file_name("Who? / What: \"Now\"", false),
            "Who  What Now lyrics.png"
        );
        assert_eq!(file_name("Fin. ", false), "Fin lyrics.png");
        assert_eq!(file_name("<>", false), "Lily lyrics.png");
        assert_eq!(file_name("Midnight", true), "Midnight lyrics.mp4");
        assert_eq!(file_name("<>", true), "Lily lyrics.mp4");
    }

    #[test]
    fn bitmaps_run_from_the_bottom_in_bgra() {
        let mut picture = Picture::new(1, 2);
        picture.make_mut_slice()[0] = Rgba8Pixel::new(1, 2, 3, 255);
        picture.make_mut_slice()[1] = Rgba8Pixel::new(4, 5, 6, 255);
        let dib = dib(&picture);
        assert_eq!(dib.len(), 40 + 8);
        assert_eq!(dib[..4], 40u32.to_le_bytes());
        assert_eq!(dib[8..12], 2u32.to_le_bytes(), "positive height, bottom up");
        assert_eq!(dib[40..], [6, 5, 4, 255, 3, 2, 1, 255]);
    }

    #[test]
    fn static_frame_skip_detects_active_word_and_zero_length_transitions() {
        let spans = merge_word_spans(vec![(2.0, 2.5), (2.5, 3.0), (5.0, 5.0), (1.0, 1.4)]);
        assert_eq!(spans, vec![(1.0, 1.4), (2.0, 3.0), (5.0, 5.0)]);
        assert!(!frame_changes(&spans, 0.0, 0.5));
        assert!(frame_changes(&spans, 0.97, 1.0));
        assert!(frame_changes(&spans, 1.38, 1.42));
        assert!(!frame_changes(&spans, 1.42, 1.46));
        assert!(!frame_changes(&spans, 1.5, 1.97));
        assert!(frame_changes(&spans, 1.97, 2.01));
        assert!(frame_changes(&spans, 4.97, 5.0));
        assert!(!frame_changes(&spans, 5.0, 5.03));
        assert!(!frame_changes(&[], 0.0, 1.0));
    }

    /// `cargo test --locked draws_a_card -- --ignored --test-threads=1`
    /// writes it to the temp folder to look at.
    #[test]
    #[ignore = "draws through the window system"]
    fn draws_a_card() {
        let card = LyricCardWindow::new().unwrap();
        card.set_song("A song with a long title that runs past the card's edge".into());
        card.set_artists("Its artist".into());
        // Long enough to need smaller type than the steps give.
        let lines: Vec<SharedString> = (1..=5)
            .map(|i| {
                format!(
                    "Line {i} of the lyrics, {}",
                    "long enough to wrap, ".repeat(6)
                )
                .into()
            })
            .collect();
        card.set_lines(ModelRc::new(VecModel::from(lines)));
        let image = |pixels: [Rgba8Pixel; 4]| {
            let mut buffer = Picture::new(2, 2);
            buffer.make_mut_slice().copy_from_slice(&pixels);
            Image::from_rgba8(buffer)
        };
        let (red, green, blue, grey) = (
            Rgba8Pixel::new(120, 20, 40, 255),
            Rgba8Pixel::new(20, 90, 40, 255),
            Rgba8Pixel::new(20, 40, 120, 255),
            Rgba8Pixel::new(60, 60, 60, 255),
        );
        card.set_backdrop(image([red, green, blue, grey]));
        card.set_cover(image([grey, red, green, blue]));
        draw_to_temp(&card, CARD_SIZE, "lily lyric card.png");
    }

    /// `cargo test --locked draws_a_lyric_video_layers -- --ignored --test-threads=1`
    /// checks Story layout, timed word sweep, and transparent `layer = 2` compositing.
    #[test]
    #[ignore = "draws through the window system"]
    fn draws_a_lyric_video_layers() {
        let card = LyricCardWindow::new().unwrap();
        card.set_song("Midnight City".into());
        card.set_artists("M83".into());
        let lines = vec![
            SharedString::from("Waiting in a car"),
            SharedString::from("Waiting for a ride in the dark"),
        ];
        let line1 = "Waiting in a car";
        let line2 = "Waiting for a ride in the dark";
        let words = vec![
            ModelRc::new(VecModel::from(
                Lyrics::spread(line1, 1.0, 3.0)
                    .into_iter()
                    .map(|w| LyricWord {
                        text: w.text(line1).into(),
                        start: w.start,
                        end: w.end,
                    })
                    .collect::<Vec<_>>(),
            )),
            ModelRc::new(VecModel::from(
                Lyrics::spread(line2, 3.2, 6.0)
                    .into_iter()
                    .map(|w| LyricWord {
                        text: w.text(line2).into(),
                        start: w.start,
                        end: w.end,
                    })
                    .collect::<Vec<_>>(),
            )),
        ];
        card.set_lines(ModelRc::new(VecModel::from(lines)));
        card.set_words(ModelRc::new(VecModel::from(words)));
        let mut art = Picture::new(64, 64);
        for (i, p) in art.make_mut_slice().iter_mut().enumerate() {
            let x = (i % 64) as u8;
            let y = (i / 64) as u8;
            *p = Rgba8Pixel::new(180u8.saturating_sub(x), 40 + y, 160, 255);
        }
        let (frosted, lum) = images::frost_from_rgba(&art).unwrap();
        card.set_cover(Image::from_rgba8(art));
        card.set_frosted(Image::from_rgba8(frosted));
        card.set_frost_scrim(images::frost_scrim(lum));
        card.set_style(1);
        card.set_shape(1);
        card.set_timed(true);
        card.set_time(2.4);

        card.set_layer(1);
        let still = draw(&card, STORY_SIZE).unwrap();
        assert_eq!((still.width(), still.height()), (1080, 1920));
        assert_eq!(still.as_slice()[0].a, 255, "still layer is opaque");

        card.set_layer(2);
        let overlay = draw(&card, STORY_SIZE).unwrap();
        assert_eq!((overlay.width(), overlay.height()), (1080, 1920));
        assert_eq!(
            overlay.as_slice()[0].a,
            0,
            "lines layer background is transparent"
        );
        assert!(
            overlay.as_slice().iter().any(|p| p.a > 200),
            "lines layer contains lit glyph pixels"
        );
        assert!(
            overlay
                .as_slice()
                .iter()
                .any(|p| (100..=150).contains(&p.a)),
            "lines layer contains dim unsung glyph pixels"
        );

        card.set_layer(0);
        draw_to_temp(&card, STORY_SIZE, "lily lyric story frost.png");
    }

    /// `cargo test --locked draws_a_replay_card -- --ignored --test-threads=1`
    /// writes it to the temp folder to look at.
    #[test]
    #[ignore = "draws through the window system"]
    fn draws_a_replay_card() {
        let card = crate::ReplayCardWindow::new().unwrap();
        card.set_year(2026);
        card.set_minutes(12345);
        card.set_plays(crate::api::plays(2345).into());
        card.set_song(crate::StoryRow {
            title: "A song with a long title that runs past the card's edge".into(),
            subtitle: "Its artist".into(),
            art: Image::default(),
        });
        card.set_artist("The artist played most".into());
        let mut cover = Picture::new(2, 2);
        let grey = Rgba8Pixel::new(60, 60, 60, 255);
        cover.make_mut_slice().fill(grey);
        card.set_cover(Image::from_rgba8(cover));
        draw_to_temp(&card, CARD_SIZE, "lily replay card.png");
    }

    fn draw_to_temp(card: &impl ComponentHandle, size: PhysicalSize, name: &str) {
        let picture = draw(card, size).unwrap();
        assert_eq!(
            (picture.width(), picture.height()),
            (size.width, size.height)
        );
        let path = std::env::temp_dir().join(name);
        png(&picture, std::fs::File::create(&path).unwrap()).unwrap();
        println!("{}", path.display());
    }
}
