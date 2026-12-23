//! Everything here runs on the UI thread; network and disk work runs on
//! Tokio and comes back through `slint::spawn_local`.

mod account;
mod artwork;
mod bind;
mod browse;
mod dialogs;
mod headphones;
mod hotkeys;
mod library;
mod lossless;
mod mcp;
mod now_playing;
mod palette;
mod playback;
mod preferences;
mod self_test;
mod session;
mod settings_search;
mod state;
mod tasks;
mod undo;
mod updates;
mod window;

use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::{HashMap, HashSet},
    rc::Rc,
    sync::{
        Arc, Mutex, PoisonError, TryLockError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use raw_window_handle::HasWindowHandle;
use slint::{ComponentHandle, ModelRc, SharedString, Timer, TimerMode, VecModel};
use tokio::{runtime::Handle, task::AbortHandle};

use crate::{
    AccentChoice, Api as ApiGlobal, AppWindow, CardItem, ChapterItem, MiniPlayer, RelatedItem,
    RowItem, SettingsExtras,
    api::{self, Api, Page, Route},
    audio::{AutomixAnalyses, AutomixStore, Player, PlayerEvent, eq},
    beat_model,
    downloads::Downloads,
    google_sign_in::SignIn,
    i18n::{self, tr},
    images, local,
    platform::media_controls::{Action, Controls},
    presence::PresenceHandle,
    queue::{Queue, Repeat},
    settings::{
        self, AUDIO_CACHE_MB, Accent, AutomixMemory, CROSSFADE_SECS, LyricsTranslation,
        RADIO_MINUTES, Settings,
    },
    sponsorblock::SegmentMemory,
    update,
};
use artwork::RowArt;
pub(crate) use now_playing::mini::window_attributes as mini_window_attributes;
use playback::premium_state::PremiumShared;
use preferences::{proxy_detail, proxy_mode};
use state::{HistoryEntry, State};

const TICK: Duration = Duration::from_millis(250);
/// Slower tick while the main window is hidden/minimised and the mini player is closed.
const TICK_HIDDEN: Duration = Duration::from_millis(1_000);
/// In the order Settings lists them.
const SPEEDS: [f32; 6] = [0.8, 0.9, 1.0, 1.1, 1.2, 1.3];
/// Equaliser animation step; a few frames a second keeps repaints cheap.
const EQ_FRAME: Duration = Duration::from_millis(125);
const TOAST_FOR: Duration = Duration::from_secs(5);
/// After the first page has had the network.
const AFTER_STARTUP: Duration = Duration::from_secs(10);
const UPDATE_CHECK_EVERY: Duration = Duration::from_secs(12 * 60 * 60);
/// Debounce before persisting cached Automix analyses to disk.
const AUTOMIX_SAVE_AFTER: Duration = Duration::from_secs(60);
const IDLE_TRIM_AFTER: Duration = Duration::from_secs(15);

type AutomixTrackers = (
    Option<Arc<dyn crate::audio::BeatTracking>>,
    Option<Arc<dyn crate::audio::VocalTracking>>,
);

// Lazily loads AutomixMemory on first audio-thread use and marks dirty on writes.
struct AutomixStoreBridge {
    memory: Arc<Mutex<Option<AutomixMemory>>>,
    dirty: Arc<AtomicBool>,
}

impl AutomixStore for AutomixStoreBridge {
    fn get(&self, key: &str, bytes: u64) -> Option<AutomixAnalyses> {
        let mut guard = self.memory.lock().unwrap_or_else(PoisonError::into_inner);
        let memory = guard.get_or_insert_with(AutomixMemory::load);
        let revision = memory.revision();
        let analyses = memory.analyses(key, bytes);
        // A hit a day or more on bumps the revision, so its LRU stamp gets saved.
        if memory.revision() != revision {
            self.dirty.store(true, Ordering::Release);
        }
        analyses
    }

    fn put(&self, key: &str, bytes: u64, analyses: AutomixAnalyses) {
        self.memory
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert_with(AutomixMemory::load)
            .keep(analyses, key, bytes);
        self.dirty.store(true, Ordering::Release);
    }
}

/// A copy of unsaved analyses with its revision and save ticket, the ticket
/// taken under the lock so a later copy never loses to an earlier one.
fn automix_unsaved(memory: &Mutex<Option<AutomixMemory>>) -> Option<(AutomixMemory, u64, u64)> {
    let memory = memory.lock().unwrap_or_else(PoisonError::into_inner);
    let (copy, revision) = memory.as_ref()?.unsaved()?;
    Some((copy, revision, settings::AUTOMIX_SAVES.ticket()))
}

/// 4-state UI status for Automix models: 0 absent, 1 downloading, 2 partial, 3 complete.
fn automix_model_ui_state(models: &beat_model::AutomixModels, progress: Option<f32>) -> i32 {
    if progress.is_some() {
        1
    } else if models.is_empty() {
        0
    } else if models.is_complete() {
        3
    } else {
        2
    }
}

/// Detail line shown under Settings > Playback > Automix models.
fn automix_model_detail(models: &beat_model::AutomixModels) -> String {
    if models.is_complete() {
        tr!("Detects beats, bars and vocals on this PC.").to_owned()
    } else if models.is_empty() {
        tr!(
            "Detects beats, bars and vocals on this PC. {} download.",
            preferences::size_text(models.download_bytes())
        )
    } else {
        tr!(
            "Update available ({}). Keeps your installed models.",
            preferences::size_text(models.download_bytes())
        )
    }
}

pub struct App {
    ui: slint::Weak<AppWindow>,
    rt: Handle,
    api: Api,
    player: Player,
    presence: PresenceHandle,
    window_attached: Cell<bool>,
    media: Rc<RefCell<Option<Controls>>>,
    media_tried: Cell<bool>,
    media_track_id: RefCell<Option<String>>,
    media_thumb_gen: Rc<Cell<u64>>,
    media_thumb_tier: Rc<RefCell<Option<(String, u8)>>>,
    /// Coalesces same-turn SMTC `display_updater.Update()` calls into one 0 ms UI flush.
    media_flush_timer: Rc<Timer>,
    /// Where the overlay and Discord were last told playback was, and when.
    reported: Cell<Option<(f64, Instant)>>,
    /// Hides the cursor over the full player once it sits still.
    cursor_timer: Timer,
    cursor_moved: Cell<Instant>,
    cursor_hidden: Cell<bool>,
    state: RefCell<State>,
    /// The page's rows, replaced for each new page (`App::show_page`).
    rows: RefCell<Rc<VecModel<RowItem>>>,
    /// The page `rows` were built for.
    rows_route: RefCell<Option<Route>>,
    // filtered rows currently shown while a page find is active
    find_rows: RefCell<Option<Rc<VecModel<RowItem>>>>,
    // active page find query so in-place page updates can re-run it
    find_query: RefCell<String>,
    // bumped on every find edit or close to drop stale background matches
    find_generation: Arc<AtomicU64>,
    // cached folded and transliterated row keys for the open page
    row_search: Arc<Mutex<browse::row_search::RowSearchCache>>,
    library: Rc<VecModel<CardItem>>,
    queue_model: Rc<now_playing::queue_model::QueueModel>,
    eq_gains: Rc<VecModel<f32>>,
    /// Queue revision the queue model shows.
    queue_shown: Cell<Option<u64>>,
    selection: RefCell<now_playing::queue_panel::Selection>,
    /// The page's and the queue's row artwork.
    row_art: RowArt,
    queue_art: RowArt,
    /// The side panel's Related tab, its rows and their artwork.
    related: RefCell<now_playing::related::Related>,
    related_model: Rc<VecModel<RelatedItem>>,
    related_art: RowArt,
    /// Settles Related fetches by 500 ms so rapid skips never hit YouTube.
    related_timer: Timer,
    /// Each lazy grid's cards near the screen, by page row, as it last said.
    grid_lines: RefCell<HashMap<usize, (usize, usize)>>,
    /// The page's and the queue's artwork is let go while the window is hidden.
    art_hidden: Cell<bool>,
    // Tracks whether hidden-window work was paused so tray restore only resumes once.
    hidden_paused: Cell<bool>,
    /// Lets go of that artwork once the window has stayed minimised a while.
    art_trim_timer: Timer,
    idle_trim_timer: Timer,
    /// Stops itself once idle; `wake_tick` starts it again.
    tick: Timer,
    /// Wakes a timed sleep as its minutes shown change.
    sleep_timer: Timer,
    /// Ticks in a row with nothing to do.
    tick_idle: Cell<u8>,
    /// Runs only while playing on screen (`sync_eq`).
    eq_timer: Timer,
    /// Lights up the next lyric line as it starts, between ticks.
    lyric_timer: Timer,
    /// Preview timer and active video export for the lyric share dialog.
    lyric_share: now_playing::lyric_card::ShareState,
    premium: Arc<PremiumShared>,
    premium_shown: Cell<u8>,
    toast_timer: Timer,
    /// An edit while its toast offers Undo; outside `state`, so a toast shown
    /// under a `state` borrow can still send it.
    undo: RefCell<Option<undo::Edit>>,
    /// Edits on their way, each finishing under the account it was made in.
    undo_send: RefCell<Vec<undo::Sending>>,
    /// The client edits go with, pinned to the account the window shows.
    edit_api: RefCell<Api>,
    suggest_timer: Timer,
    sign_in_window: RefCell<Option<SignIn>>,
    sign_in_timer: Timer,
    lyrics_pass: RefCell<Option<now_playing::lyrics::PassCheck>>,
    lossless_pass: RefCell<Option<lossless::LosslessCheck>>,
    /// Answers the local MCP bridge's tool calls on the UI thread.
    mcp_pump: RefCell<Option<Timer>>,
    motion: Arc<crate::motion::Motion>,
    /// The full player's animated artwork, while one plays.
    motion_playing: RefCell<Option<now_playing::motion::Playing>>,
    motion_timer: Timer,
    /// Bumped as the clip is stopped, so a late lookup starts none.
    motion_generation: Cell<u64>,
    /// 1.5 s settle delay before fetching animated artwork over the network.
    motion_delay_timer: Timer,
    /// In-flight animated artwork lookup aborted on hide, skip, or stop.
    motion_fetch: Cell<Option<AbortHandle>>,
    update: RefCell<Option<update::Update>>,
    /// The found update's verified installer, waiting for quit.
    update_staged: RefCell<Option<update::Staged>>,
    /// The installer download under way, aborted when Battery Saver comes on.
    update_download: RefCell<Option<AbortHandle>>,
    update_timer: Timer,
    cookie_timer: Timer,
    /// Fetches the AI music list again once a day, or after a failure.
    ai_artists_timer: Timer,
    /// Failed fetches of it in a row, which lengthen the wait.
    ai_artists_failures: Cell<u32>,
    /// The load in flight, aborted as another starts or the switch goes off.
    ai_artists_load: Cell<Option<AbortHandle>>,
    /// Set by the switch until a fresh list lands or the switch goes off.
    ai_artists_purge_owed: Cell<bool>,
    /// A song stopped offline, waiting for the network.
    network_wait: Cell<Option<AbortHandle>>,
    /// App-wide offline-to-online watcher flushing scrobbles, deferred ratings, and skipped art.
    online_watch: Cell<Option<AbortHandle>>,
    /// The current song's stream resolve, aborted once another starts or playback stops.
    stream_resolve: Cell<Option<AbortHandle>>,
    /// Coalesces concurrent audio downloads and stream resolves across playback/prefetch/downloads.
    audio_transfers: Arc<crate::audio::AudioTransfers>,
    guess: playback::ahead::Guess,
    persist_timer: Timer,
    session_cache: RefCell<settings::SessionCache>,
    /// Saves Replay's plays a while after the first since the last save.
    replay_timer: Timer,
    /// Retries scrobbles a service could not take.
    scrobble_timer: Timer,
    /// Debounces `nowPlaying` scrobble updates by 4 s so quick skips stay quiet.
    scrobble_now_playing_timer: Timer,
    /// Settles replays heatmap lookups by 1.5 s on non-episode tracks.
    replays_timer: Timer,
    /// Delays next-track prefetch by 4 s and cancels stale in-flight resolves.
    prefetch_timer: Timer,
    prefetch_pending: RefCell<Option<String>>,
    prefetch_handles: RefCell<HashMap<String, AbortHandle>>,
    /// Debounces writes to `song-versions-2.json`.
    song_versions_timer: Timer,
    /// Local files found this run to carry their own cover art, or to have none
    /// anywhere, so they aren't probed again.
    embedded_cover_checked: RefCell<HashSet<String>>,
    /// Serialises Explore's "Your artists" library refresh queue.
    explore_artists_ticket: Cell<u64>,
    explore_artists_queued: Cell<bool>,
    /// The signed-in Home, asked for as the app starts, for the first visit.
    home_ahead: RefCell<Option<HomeAhead>>,
    /// The local files as last read, loaded with the first scan.
    local: Arc<Mutex<Option<local::Library>>>,
    watcher: RefCell<Option<local::Watcher>>,
    /// Set while a check after files changed runs, to whether they changed again since.
    local_check: Cell<Option<bool>>,
    /// The local library's revision Local files last showed.
    local_shown: Cell<u64>,
    /// The FLAC and M4A files songs play from, with the library revision they were
    /// read from; `None` while `own_flacs` is off.
    own_flacs: RefCell<Option<(u64, Arc<local::Matches>)>>,
    /// Bumped whenever own-file matches rebuild so stale async scans drop cleanly.
    own_flacs_generation: Cell<u64>,
    /// Songs whose own file failed to play this run, which stream instead.
    own_flacs_failed: RefCell<HashSet<String>>,
    /// YouTube's loudness for songs whose own file has no ReplayGain, by
    /// video ID; `None` while asked, or should YouTube have none.
    own_flacs_loudness: RefCell<HashMap<String, Option<f32>>>,
    /// Settings' devices after "System default": cpal ID and name.
    output_devices: RefCell<Vec<(String, String)>>,
    /// The cpal ID of the device the engine last opened, until another is chosen.
    playing_on: RefCell<Option<String>>,
    /// Windows' default device as last listed.
    default_output: RefCell<Option<String>>,
    /// AutoEq's models the last search found, at most a page.
    headphones_found: RefCell<Vec<crate::autoeq::Model>>,
    /// The search in flight, aborted as the next key comes.
    headphones_search: Cell<Option<AbortHandle>>,
    /// Bumped by each pick and Remove, so only the last pick's correction lands.
    headphones_pick: Cell<u64>,
    /// The latest Storage measurement shown, so an older one never replaces it.
    storage_shown: Cell<u64>,
    import: RefCell<library::import::Import>,
    tray: OnceCell<crate::platform::tray::Tray>,
    thumbbar: OnceCell<crate::platform::thumbbar::ThumbBar>,
    /// Waits out quick skips before a new song's toast.
    song_toast_timer: Timer,
    /// Bumped by each new song, so a toast for one gone by never shows.
    song_toast_gen: Arc<AtomicU64>,
    /// Whether Windows' Battery Saver is on, to keep motion and read-ahead quiet.
    saving_power: Cell<bool>,
    /// Set as the window minimises on its way to the tray.
    hide_pending: Cell<bool>,
    /// Set once `quit` has run, as Windows' end of session can call it again.
    quit_done: Cell<bool>,
    /// Set while a restore applies, so settings.json is saved once at its end.
    restoring: Cell<bool>,
    mini: RefCell<Option<MiniPlayer>>,
    /// Disk-backed Automix analysis cache shared with the audio thread.
    automix: Arc<Mutex<Option<AutomixMemory>>>,
    automix_dirty: Arc<AtomicBool>,
    automix_timer: Timer,
    /// Optional Automix neural models (`Beat This!`, `LilyEvents`, `LilyVocals`) state and task.
    automix_models: RefCell<beat_model::AutomixModels>,
    active_automix_models: RefCell<beat_model::AutomixModels>,
    model_progress: Cell<Option<f32>>,
    model_install: Cell<Option<AbortHandle>>,
    model_generation: Arc<AtomicU64>,
    model_removing: Cell<bool>,
    /// Non-essential requests held back on non-gapless starts until sound or timeout.
    deferred_start: RefCell<Option<playback::DeferredStart>>,
    deferred_timer: Timer,
    /// Fires on the beat when a SponsorBlock segment starts before the next tick.
    sponsor_timer: Timer,
    /// Generation and start timestamp for an active SponsorBlock skip Undo toast.
    sponsor_undo: Cell<Option<(u64, f64)>>,
    /// Debounces writes to `segments.json`.
    segments_timer: Timer,
    /// Podcast chapters listed in the side panel's Chapters tab.
    chapters_model: Rc<VecModel<ChapterItem>>,
    /// Active "Is playback working?" self-test dialog state.
    self_test: RefCell<self_test::SelfTestState>,
    /// Active Replay listening history import dialog state.
    history_import: RefCell<library::replay::HistoryImportState>,
    /// Active dialog states for credits, versions, local match, and folders.
    dialogs: RefCell<dialogs::Dialogs>,
    /// The command palette's entries, only while it's open.
    palette: RefCell<Option<palette::Palette>>,
    // active mDNS browse task and discovered receivers while the Cast picker is open
    cast_browse: Cell<Option<AbortHandle>>,
    cast_opening: Cell<Option<AbortHandle>>,
    casting: RefCell<Option<playback::cast::Casting>>,
    cast_link: RefCell<Option<playback::cast::CastLink>>,
    cast_devices: RefCell<Vec<crate::cast::CastDevice>>,
    // per-login brand channels cache, inactive account avatars, and switcher id order
    channels: RefCell<Option<(u64, Vec<crate::api::AccountChannel>)>>,
    channels_load: Cell<Option<AbortHandle>>,
    account_avatars: RefCell<HashMap<u64, slint::Image>>,
    other_account_ids: RefCell<Vec<u64>>,
    // Replay custom date range picker and Replay Story runtime state
    replay_range: RefCell<Option<library::replay::RangePickerState>>,
    story_runtime: library::replay::StoryRuntime,
    // tracks whether Win32 display wake lock is currently held by this thread
    screen_awake: Cell<bool>,
    // serialises YouTube rating calls with Last.fm love/unlove updates
    rating_lock: Arc<tokio::sync::Mutex<()>>,
    // parsed backup waiting for user confirmation before restoring
    pending_restore: RefCell<Option<settings::ParsedBackup>>,
    // bumped on restore picks, confirm, cancel, and Settings close to drop stale reads
    restore_generation: Cell<u64>,
    // prevents overlapping playlist exports while fetching or saving
    exporting_playlist: Cell<bool>,
    /// The wait to resume downloads paused offline.
    download_online_wait: Cell<Option<AbortHandle>>,
    /// Bumped as that wait is dropped, so a late wake does nothing.
    download_online_gen: Cell<u64>,
    /// Timed retries since the user or Windows last said go, which back off then stop.
    download_online_tries: Cell<u32>,
    /// The wait to reload a page that failed, dropped as the user moves on.
    page_online_wait: Cell<Option<AbortHandle>>,
    // clears the highlighted Settings row after picking a search result
    settings_focus_timer: Timer,
    // bumped on every Settings search edit or close to drop stale matches
    settings_search_gen: Cell<u64>,
    // bumped on playlist picker open, close, or filter to drop stale matches
    picker_filter_gen: Cell<u64>,
    // bumped on folder dialog open, close, or filter to drop stale matches
    folder_filter_gen: Cell<u64>,
    /// Last `np_buffered` / `np_loading` values pushed to Slint so unchanged ticks skip UI setters.
    np_buffered: Cell<f32>,
    np_loading: Cell<bool>,
    /// `(playback.generation, position_secs)` last passed to `episodes.leave` on a tick (1 Hz).
    last_place_sec: Cell<Option<(u64, u64)>>,
    /// Tracks unsaved settings mutations and async save completion for skip-if-clean exit persist.
    settings_dirty: Cell<bool>,
    settings_pending_ticket: Cell<u64>,
    settings_saved_ticket: Arc<AtomicU64>,
    saved_volume: Cell<(f32, bool)>,
    /// Tracks Settings open->closed transitions to trim transient caches (e.g. AutoEq).
    settings_was_open: Cell<bool>,
    /// O(1) mirror of `state.download_queue` track IDs to avoid O(N^2)/O(N^3) batch scans.
    download_queued_ids: RefCell<HashSet<String>>,
    /// Debounces `downloads.json` writes during active batches and tracks off-thread flush state.
    downloads_save_timer: Timer,
    downloads_dirty: Cell<bool>,
    downloads_pending_ticket: Cell<u64>,
    downloads_saved_ticket: Arc<AtomicU64>,
}

/// Startup Home prefetch outcome: a fresh disk snapshot or a live YouTube fetch.
pub enum HomeAheadOutcome {
    FreshDisk(settings::SavedFeed, u64),
    Fetched(api::Result<Box<Page>>),
}

pub type HomeAhead = tokio::task::JoinHandle<HomeAheadOutcome>;

fn s(text: impl AsRef<str>) -> SharedString {
    SharedString::from(text.as_ref())
}

/// The colour `0xRRGGBB`, ignoring any alpha byte.
fn opaque(rgb: u32) -> slint::Color {
    slint::Color::from_argb_encoded(0xff00_0000 | (rgb & 0x00ff_ffff))
}

// eq bars animate only while local audio is actively playing on a visible screen
fn eq_timer_should_run(
    casting: bool,
    playing_now: bool,
    window_shown: bool,
    full_player: bool,
    queue_drawer: bool,
) -> bool {
    !casting && playing_now && window_shown && !(full_player && !queue_drawer)
}

// non-Home starts skip Home's personal-feed refresh, so refresh the account avatar directly
fn should_refresh_account_on_start(signed_in: bool, start_route: &Route) -> bool {
    signed_in && *start_route != Route::Home
}

/// The local date and time, or UTC when Windows will not say the offset.
fn local_now() -> time::OffsetDateTime {
    time::OffsetDateTime::now_local().unwrap_or_else(|_| time::OffsetDateTime::now_utc())
}

impl App {
    pub fn new(
        ui: &AppWindow,
        rt: Handle,
        api: Api,
        settings: Settings,
        home_ahead: Option<HomeAhead>,
    ) -> Rc<Self> {
        let weak = ui.as_weak();
        let player = Player::spawn(move |event| {
            let (kind, message) = match event {
                PlayerEvent::Started => ("started", String::new()),
                PlayerEvent::Advanced => ("advanced", String::new()),
                PlayerEvent::NextDropped => ("next-dropped", String::new()),
                PlayerEvent::NextFailed { dropped } => {
                    ("next-failed", if dropped { "dropped" } else { "" }.into())
                }
                PlayerEvent::Ended => ("ended", String::new()),
                PlayerEvent::LoopDropped => ("loop-dropped", String::new()),
                PlayerEvent::Error(e) => ("error", e),
                PlayerEvent::Dropped(e) => ("dropped", e),
                PlayerEvent::Unplugged => ("unplugged", String::new()),
                PlayerEvent::NoDevice => ("no-device", String::new()),
                PlayerEvent::Output(id) => ("output", id),
            };
            let _ = weak.upgrade_in_event_loop(move |ui| {
                ui.invoke_player_event(kind.into(), message.into())
            });
        });
        player.set_volume(if settings.muted { 0.0 } else { settings.volume });
        player.set_normalise(settings.normalise);
        player.set_equaliser(
            settings.equaliser(settings.output_device.as_ref().map(|d| d.id.as_str())),
        );
        player.set_crossfeed(settings.crossfeed);
        player.set_widen(settings.widen);
        player.set_mono(settings.mono);
        player.set_balance(settings.balance);
        player.set_reverb(settings.reverb);
        player.set_reverb_mix(settings.reverb_mix);
        player.set_speed(settings.speed);
        player.set_skip_silence(settings.skip_silence);
        player.set_pause_on_unplug(settings.pause_on_unplug);
        player.set_output_device(settings.output_device.as_ref().map(|d| d.id.clone()));
        let sponsor_on = !settings.sponsor_block.is_empty();
        // Loaded off the UI thread by `follow_automix_models` once the window is up.
        let automix = Arc::new(Mutex::new(None));
        let automix_dirty = Arc::new(AtomicBool::new(false));
        player.set_automix_store(Some(Arc::new(AutomixStoreBridge {
            memory: Arc::clone(&automix),
            dirty: Arc::clone(&automix_dirty),
        })));

        let premium = PremiumShared::new(settings.premium_account, settings.no_premium);
        settings::remove_old_cookie();
        let presence = PresenceHandle::spawn().expect("presence thread spawns");
        let mut queue = Queue::new();
        queue.repeat = Repeat::from_index(settings.repeat);
        let initial_volume = (settings.volume, settings.muted);
        let edit_api = RefCell::new(api.pinned());

        let app = Rc::new_cyclic(|weak| Self {
            ui: ui.as_weak(),
            rt,
            api,
            player,
            presence,
            window_attached: Cell::new(false),
            media: Rc::new(RefCell::new(None)),
            media_tried: Cell::new(false),
            media_track_id: RefCell::new(None),
            media_thumb_gen: Rc::new(Cell::new(0)),
            media_thumb_tier: Rc::new(RefCell::new(None)),
            media_flush_timer: Rc::new(Timer::default()),
            reported: Cell::new(None),
            cursor_timer: Timer::default(),
            cursor_moved: Cell::new(Instant::now()),
            cursor_hidden: Cell::new(false),
            state: RefCell::new(State {
                lyrics: now_playing::lyrics::Lyrics::load(),
                song_versions: settings::SongVersionsCache::load(),
                history: settings::History::load(),
                episodes: settings::Episodes::load(),
                searches: settings::Searches::load(),
                downloads: Downloads::load(),
                versions: settings::Versions::load(),
                local_library: settings::LocalLibrary::load(),
                local_matches: settings::local_matches::LocalMatches::load(),
                segments: if sponsor_on {
                    SegmentMemory::load()
                } else {
                    SegmentMemory::default()
                },
                ..State::new(settings, queue, account::scrobble::Scrobbler::load())
            }),
            rows: RefCell::default(),
            rows_route: RefCell::default(),
            find_rows: RefCell::default(),
            find_query: RefCell::default(),
            find_generation: Arc::new(AtomicU64::new(0)),
            row_search: Arc::default(),
            library: Rc::new(VecModel::default()),
            queue_model: Rc::new(now_playing::queue_model::QueueModel::for_app(weak.clone())),
            eq_gains: Rc::new(VecModel::from(vec![0.0; eq::BANDS.len()])),
            queue_shown: Cell::new(None),
            selection: RefCell::default(),
            row_art: RowArt::default(),
            queue_art: RowArt::default(),
            related: RefCell::default(),
            related_model: Rc::new(VecModel::default()),
            related_art: RowArt::default(),
            related_timer: Timer::default(),
            grid_lines: RefCell::default(),
            art_hidden: Cell::new(false),
            hidden_paused: Cell::new(false),
            art_trim_timer: Timer::default(),
            idle_trim_timer: Timer::default(),
            tick: Timer::default(),
            sleep_timer: Timer::default(),
            tick_idle: Cell::new(0),
            eq_timer: Timer::default(),
            lyric_timer: Timer::default(),
            lyric_share: now_playing::lyric_card::ShareState::default(),
            premium: Arc::new(premium),
            premium_shown: Cell::new(u8::MAX),
            toast_timer: Timer::default(),
            undo: RefCell::new(None),
            undo_send: RefCell::default(),
            edit_api,
            suggest_timer: Timer::default(),
            sign_in_window: RefCell::new(None),
            sign_in_timer: Timer::default(),
            lyrics_pass: RefCell::new(None),
            lossless_pass: RefCell::new(None),
            mcp_pump: RefCell::new(None),
            motion: Arc::new(crate::motion::Motion::new()),
            motion_playing: RefCell::new(None),
            motion_timer: Timer::default(),
            motion_generation: Cell::new(0),
            motion_delay_timer: Timer::default(),
            motion_fetch: Cell::new(None),
            update: RefCell::new(None),
            update_staged: RefCell::new(None),
            update_download: RefCell::new(None),
            update_timer: Timer::default(),
            cookie_timer: Timer::default(),
            ai_artists_timer: Timer::default(),
            ai_artists_failures: Cell::new(0),
            ai_artists_load: Cell::new(None),
            ai_artists_purge_owed: Cell::new(false),
            network_wait: Cell::new(None),
            online_watch: Cell::new(None),
            stream_resolve: Cell::new(None),
            audio_transfers: Arc::new(crate::audio::AudioTransfers::new()),
            guess: Default::default(),
            persist_timer: Timer::default(),
            session_cache: RefCell::default(),
            replay_timer: Timer::default(),
            scrobble_timer: Timer::default(),
            scrobble_now_playing_timer: Timer::default(),
            replays_timer: Timer::default(),
            prefetch_timer: Timer::default(),
            prefetch_pending: RefCell::new(None),
            prefetch_handles: RefCell::default(),
            song_versions_timer: Timer::default(),
            embedded_cover_checked: RefCell::default(),
            explore_artists_ticket: Cell::new(0),
            explore_artists_queued: Cell::new(false),
            home_ahead: RefCell::new(home_ahead),
            local: Arc::default(),
            watcher: RefCell::new(None),
            local_check: Cell::new(None),
            local_shown: Cell::new(0),
            own_flacs: RefCell::default(),
            own_flacs_generation: Cell::new(0),
            own_flacs_failed: RefCell::default(),
            own_flacs_loudness: RefCell::default(),
            output_devices: RefCell::default(),
            playing_on: RefCell::default(),
            default_output: RefCell::default(),
            headphones_found: RefCell::default(),
            headphones_search: Cell::new(None),
            headphones_pick: Cell::new(0),
            storage_shown: Cell::new(0),
            import: RefCell::default(),
            tray: OnceCell::new(),
            thumbbar: OnceCell::new(),
            song_toast_timer: Timer::default(),
            song_toast_gen: Arc::default(),
            saving_power: Cell::new(crate::platform::battery_saver()),
            hide_pending: Cell::new(false),
            quit_done: Cell::new(false),
            restoring: Cell::new(false),
            mini: RefCell::new(None),
            automix,
            automix_dirty,
            automix_timer: Timer::default(),
            automix_models: RefCell::default(),
            active_automix_models: RefCell::default(),
            model_progress: Cell::new(None),
            model_install: Cell::new(None),
            model_generation: Arc::new(AtomicU64::new(0)),
            model_removing: Cell::new(false),
            deferred_start: RefCell::new(None),
            deferred_timer: Timer::default(),
            sponsor_timer: Timer::default(),
            sponsor_undo: Cell::new(None),
            segments_timer: Timer::default(),
            chapters_model: Rc::new(VecModel::default()),
            self_test: RefCell::default(),
            history_import: RefCell::default(),
            dialogs: RefCell::default(),
            palette: RefCell::default(),
            cast_browse: Cell::new(None),
            cast_opening: Cell::new(None),
            casting: RefCell::default(),
            cast_link: RefCell::default(),
            cast_devices: RefCell::default(),
            channels: RefCell::default(),
            channels_load: Cell::new(None),
            account_avatars: RefCell::default(),
            other_account_ids: RefCell::default(),
            replay_range: RefCell::default(),
            story_runtime: library::replay::StoryRuntime::default(),
            screen_awake: Cell::new(false),
            rating_lock: Arc::new(tokio::sync::Mutex::new(())),
            pending_restore: RefCell::new(None),
            restore_generation: Cell::new(0),
            exporting_playlist: Cell::new(false),
            download_online_wait: Cell::new(None),
            download_online_gen: Cell::new(0),
            page_online_wait: Cell::new(None),
            download_online_tries: Cell::new(0),
            settings_focus_timer: Timer::default(),
            settings_search_gen: Cell::new(0),
            picker_filter_gen: Cell::new(0),
            folder_filter_gen: Cell::new(0),
            np_buffered: Cell::new(0.0),
            np_loading: Cell::new(false),
            last_place_sec: Cell::new(None),
            settings_dirty: Cell::new(false),
            settings_pending_ticket: Cell::new(0),
            settings_saved_ticket: Arc::new(AtomicU64::new(0)),
            saved_volume: Cell::new(initial_volume),
            settings_was_open: Cell::new(false),
            download_queued_ids: RefCell::default(),
            downloads_save_timer: Timer::default(),
            downloads_dirty: Cell::new(false),
            downloads_pending_ticket: Cell::new(0),
            downloads_saved_ticket: Arc::new(AtomicU64::new(0)),
        });
        app.bind(ui);
        // let the lyrics hub ask the UI thread to run a Turnstile pass check
        let pass_ui = ui.as_weak();
        api::lyrics::hub::set_checker(move || {
            let _ = pass_ui.upgrade_in_event_loop(|ui| {
                ui.invoke_player_event("check-lyrics-pass".into(), SharedString::new())
            });
        });
        // let Monochrome's check ask the UI thread to run it when lossless needs a session
        let lossless_ui = ui.as_weak();
        crate::streams::monochrome::set_checker(move || {
            let _ = lossless_ui.upgrade_in_event_loop(|ui| {
                ui.invoke_player_event("check-lossless-pass".into(), SharedString::new())
            });
        });
        crate::streams::monochrome::set_enabled(app.state.borrow().settings.lossless);
        app.attach_mcp();
        app.attach_tray();
        app.apply_hotkeys();
        let languages: Vec<SharedString> = i18n::choices().into_iter().map(s).collect();
        ui.set_languages(ModelRc::new(VecModel::from(languages)));
        // As read at startup, which a change waits for.
        ui.set_language_shown(i18n::choice(&app.state.borrow().settings.language) as i32);
        // highlight the configured start page on frame 0 so the sidebar never flashes Home
        ui.set_nav_current(
            app.state
                .borrow()
                .settings
                .start_page
                .route()
                .nav_name()
                .into(),
        );
        app.apply_settings_to_ui(ui);
        let extras = ui.global::<crate::LyricsExtras>();
        let translation = app.state.borrow().settings.lyrics_translation;
        extras.set_translate(translation.is_on());
        extras.set_translate_only(translation == LyricsTranslation::Only);
        // Once, as the switches then hold them.
        ui.set_block_ai(app.state.borrow().settings.block_ai);
        ui.set_lossless(app.state.borrow().settings.lossless);
        ui.set_animated_art(app.state.borrow().settings.animated_art);
        ui.set_spotify_signed_in(app.motion.spotify_signed_in());
        let (proxy, off) = (crate::http::proxy_in_use(), crate::http::proxy_off());
        let prefs = ui.global::<SettingsExtras>();
        prefs.set_proxy_mode(proxy_mode(off, proxy.is_some()));
        prefs.set_proxy_detail(proxy_detail(off, proxy.is_some(), false).into());
        prefs.set_proxy_address(proxy.unwrap_or_default().into());
        app.show_folders();
        app.show_blocked();
        app.apply_theme(ui);
        // Set here and by the switch only, so other settings changing can't
        // wipe out a found update's line.
        ui.set_update_status(
            updates::up_to_date_status(app.state.borrow().settings.check_updates).into(),
        );
        ui.set_rows(ModelRc::from(app.rows()));
        ui.set_library(ModelRc::from(Rc::clone(&app.library)));
        ui.set_queue(ModelRc::from(Rc::clone(&app.queue_model)));
        ui.global::<ApiGlobal>()
            .set_related(ModelRc::from(Rc::clone(&app.related_model)));
        ui.set_chapters(ModelRc::from(Rc::clone(&app.chapters_model)));
        ui.set_eq_gains(ModelRc::from(Rc::clone(&app.eq_gains)));
        ui.set_eq_max_db(eq::MAX_DB);
        app.sync_automix_models_ui(None);
        prefs.set_version(env!("CARGO_PKG_VERSION").into());
        let labels: Vec<SharedString> = eq::BANDS
            .iter()
            .map(|&hz| preferences::eq_band_label(hz).into())
            .collect();
        ui.set_eq_bands(ModelRc::new(VecModel::from(labels)));
        let presets: Vec<SharedString> = (eq::PRESETS.iter())
            .map(|&(name, _)| s(i18n::text(name)))
            .collect();
        ui.set_eq_presets(ModelRc::new(VecModel::from(presets)));
        app.show_eq_presets();
        app.show_headphones();
        let accents: Vec<AccentChoice> = Accent::ALL
            .iter()
            .map(|accent| AccentChoice {
                name: s(accent.name()),
                colour: accent.rgb().map(opaque).unwrap_or_default(),
                artwork: accent.rgb().is_none(),
            })
            .collect();
        ui.set_accents(ModelRc::new(VecModel::from(accents)));
        app.show_recent_searches();
        app.show_output_device();
        let speeds: Vec<SharedString> = SPEEDS
            .iter()
            .map(|speed| format!("{}×", i18n::decimal(speed.to_string())).into())
            .collect();
        ui.set_speeds(ModelRc::new(VecModel::from(speeds)));
        let lengths: Vec<SharedString> = CROSSFADE_SECS
            .iter()
            .map(|secs| tr!("{} s", secs).into())
            .collect();
        ui.set_crossfade_lengths(ModelRc::new(VecModel::from(lengths)));
        let lengths: Vec<SharedString> = RADIO_MINUTES
            .iter()
            .map(|&minutes| match minutes {
                0 => s(tr!("Any length")),
                _ => tr!("Up to {} min", minutes).into(),
            })
            .collect();
        ui.set_radio_lengths(ModelRc::new(VecModel::from(lengths)));
        let sizes: Vec<SharedString> = AUDIO_CACHE_MB
            .iter()
            .map(|&mb| preferences::size_text(settings::mb_bytes(mb)).into())
            .collect();
        ui.set_audio_cache_sizes(ModelRc::new(VecModel::from(sizes)));
        // Until measured as Storage shows.
        ui.set_audio_cache_detail(
            tr!("Songs played lately, kept so they play again without the network.").into(),
        );
        app
    }

    fn ui(&self) -> AppWindow {
        self.ui.upgrade().expect("window outlives the app")
    }

    /// A handle rather than a borrow, so editing it can't overlap a swap.
    fn rows(&self) -> Rc<VecModel<RowItem>> {
        Rc::clone(&self.rows.borrow())
    }

    // returns the active filtered find model when searching, else the page's full rows
    pub(super) fn displayed_rows(&self) -> Rc<VecModel<RowItem>> {
        self.find_rows
            .borrow()
            .as_ref()
            .map_or_else(|| self.rows(), Rc::clone)
    }

    /// True while Battery Saver, a metered network, or offline mode bars opportunistic prefetches.
    pub(super) fn skips_prefetch(&self) -> bool {
        self.saving_power.get()
            || crate::platform::network::metered()
            || crate::platform::network::offline()
    }

    /// Runs `then` once after `delay` if the app is still alive; restarting `timer` drops the last.
    pub(super) fn after(
        self: &Rc<Self>,
        timer: &Timer,
        delay: Duration,
        then: impl Fn(&Rc<Self>) + 'static,
    ) {
        let weak = Rc::downgrade(self);
        timer.start(TimerMode::SingleShot, delay, move || {
            if let Some(app) = weak.upgrade() {
                then(&app);
            }
        });
    }

    // Trims idle artwork, state slack, and heap once after 15 quiet seconds.
    pub(super) fn arm_idle_trim(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.idle_trim_timer
            .start(TimerMode::SingleShot, IDLE_TRIM_AFTER, move || {
                if let Some(app) = weak.upgrade() {
                    let ui = app.ui();
                    let playing = ui.global::<ApiGlobal>().get_is_playing();
                    app.shrink_idle_state(playing, false);
                    // Paused or stopped a while with no stream on its way: the
                    // minter's WebView2 goes now rather than after its own idle.
                    let resolving = ui.get_np_loading() || {
                        let state = app.state.borrow();
                        state.downloading.is_some() || !state.playback.prefetching.is_empty()
                    };
                    if !playing && !resolving {
                        crate::streams::evict_po_tokens();
                    }
                }
                images::trim_idle();
                crate::platform::trim_heap();
            });
    }

    /// How much faster than the clock song time passes.
    fn speed(&self) -> f64 {
        f64::from(self.state.borrow().speed())
    }

    fn show_playing(self: &Rc<Self>, playing: bool) {
        let ui = self.ui();
        ui.global::<ApiGlobal>().set_is_playing(playing);
        if playing {
            self.ensure_media_controls();
        }
        self.sync_thumbbar();
        self.show_caption(&ui, playing);
        // The words stop where the sound did, and the next tick starts them again.
        if !playing {
            let clock = ui.global::<crate::LyricsClock>();
            let at = {
                let state = self.state.borrow();
                state
                    .lyrics
                    .time(self.position(), state.settings.lyrics_offset)
            };
            clock.set_at(at as f32);
            clock.set_rate(0.0);
        }
        self.sync_mini();
        if playing && (!self.is_casting() || self.is_casting_playing()) {
            self.wake_tick();
        }
        self.sync_eq();
        self.sync_keep_screen_on();
        self.arm_idle_trim();
    }

    /// Names the song in the title bar and tray while it plays; Win32 is touched only on a change.
    fn show_caption(&self, ui: &AppWindow, playing: bool) {
        let (title, artists) = (ui.get_np_title(), ui.get_np_artists());
        let caption: SharedString = if !playing || title.is_empty() {
            "Lily".into()
        } else if artists.is_empty() {
            title
        } else {
            format!("{title} - {artists}").into()
        };
        if ui.get_window_title() == caption {
            return;
        }
        if let Some(tray) = self.tray.get() {
            tray.set_tip(&caption);
        }
        ui.set_window_title(caption);
    }

    // runs the playing row's eq animation only while local playback is actively running on screen
    pub(super) fn sync_eq(&self) {
        let ui = self.ui();
        let on = eq_timer_should_run(
            self.is_casting(),
            self.is_playing_now(),
            window::is_shown(&ui),
            ui.get_full_player(),
            ui.get_queue_drawer(),
        );
        if on != self.eq_timer.running() {
            if on {
                self.eq_timer.restart();
            } else {
                self.eq_timer.stop();
            }
        }
    }

    /// Arms a 60 s debounced disk write when the audio thread saved new Automix analyses.
    pub(super) fn maybe_schedule_automix_save(self: &Rc<Self>) {
        if !self.automix_dirty.swap(false, Ordering::AcqRel) {
            return;
        }
        self.after(&self.automix_timer, AUTOMIX_SAVE_AFTER, |app| {
            app.save_automix_in_background()
        });
    }

    fn save_automix_in_background(self: &Rc<Self>) {
        let automix = Arc::clone(&self.automix);
        // Copied off the UI thread, as the map can run to megabytes.
        let save = self.rt.spawn_blocking(move || {
            let (copy, revision, ticket) = automix_unsaved(&automix)?;
            copy.save(ticket).then_some(revision)
        });
        self.spawn(save, |app, saved| {
            if let Ok(Some(revision)) = saved
                && let Some(memory) = app
                    .automix
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_mut()
            {
                memory.saved_up_to(revision);
            }
        });
    }

    /// Flushes any unsaved Automix analyses synchronously on exit.
    pub(super) fn save_automix_now(&self) {
        self.automix_timer.stop();
        self.automix_dirty.store(false, Ordering::Release);
        if let Some((copy, revision, ticket)) = automix_unsaved(&self.automix)
            && copy.save(ticket)
            && let Some(memory) = self
                .automix
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_mut()
        {
            memory.saved_up_to(revision);
        }
    }

    /// True when Automix needs extra gapless lead time for neural beat or vocal analysis.
    pub(super) fn automix_models_lead(&self) -> bool {
        let models = self.automix_models.borrow();
        models.beats.is_some() || models.events.is_some()
    }

    /// Attaches installed Automix trackers while Automix is on, sparing unchanged warm trackers.
    pub(super) fn follow_automix_models(&self) {
        let automix_on = self.state.borrow().settings.automix;
        // Busy means loading or in use; loading under the lock reads the file once.
        let unloaded = match self.automix.try_lock() {
            Ok(guard) => guard.is_none(),
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner().is_none(),
            Err(TryLockError::WouldBlock) => false,
        };
        if automix_on && unloaded {
            let automix = Arc::clone(&self.automix);
            self.rt.spawn_blocking(move || {
                automix
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get_or_insert_with(AutomixMemory::load);
            });
        }
        let want = if automix_on {
            self.automix_models.borrow().clone()
        } else {
            beat_model::AutomixModels::default()
        };
        let mut active = self.active_automix_models.borrow_mut();
        if want.beats != active.beats {
            active.beats.clone_from(&want.beats);
            let tracker = want.beats.map(|p| {
                Arc::new(beat_model::Tracker::new(p)) as Arc<dyn crate::audio::BeatTracking>
            });
            if let Some(old) = self.player.set_beat_tracker(tracker) {
                old.unload();
            }
        }
        if want.events != active.events || want.vocals != active.vocals {
            active.events.clone_from(&want.events);
            active.vocals.clone_from(&want.vocals);
            let tracker = want.events.map(|events| {
                Arc::new(beat_model::VocalTracker::new(events, want.vocals))
                    as Arc<dyn crate::audio::VocalTracking>
            });
            if let Some(old) = self.player.set_vocal_tracker(tracker) {
                old.unload();
            }
        }
    }

    fn detach_automix_trackers(&self) -> AutomixTrackers {
        *self.active_automix_models.borrow_mut() = beat_model::AutomixModels::default();
        (
            self.player.set_beat_tracker(None),
            self.player.set_vocal_tracker(None),
        )
    }

    fn sync_automix_models_ui(&self, error: Option<&str>) {
        let ui = self.ui();
        let prefs = ui.global::<SettingsExtras>();
        let models = self.automix_models.borrow();
        let progress = self.model_progress.get();
        let state = automix_model_ui_state(&models, progress);
        let detail = automix_model_detail(&models);
        prefs.set_automix_model_state(state);
        prefs.set_automix_model_progress(progress.unwrap_or(if state == 3 { 1.0 } else { 0.0 }));
        prefs.set_automix_model_detail(detail.into());
        prefs.set_automix_model_error(error.unwrap_or_default().into());
    }

    fn settle_automix_models(&self, installed: beat_model::AutomixModels, error: Option<&str>) {
        *self.automix_models.borrow_mut() = installed;
        self.sync_automix_models_ui(error);
        self.follow_automix_models();
    }

    /// Downloads and verifies any missing Automix neural models.
    pub(super) fn install_automix_models(self: &Rc<Self>) {
        if self.model_removing.get()
            || self.model_progress.get().is_some()
            || self.automix_models.borrow().is_complete()
        {
            return;
        }
        let generation = self.model_generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.model_progress.set(Some(0.0));
        self.sync_automix_models_ui(None);
        let weak_ui = self.ui.clone();
        let gen_counter = Arc::clone(&self.model_generation);
        let work = async move {
            let error = match beat_model::AutomixModels::install(move |pct| {
                if gen_counter.load(Ordering::Acquire) != generation {
                    return;
                }
                let pct = pct as f32;
                let gen_inner = Arc::clone(&gen_counter);
                let _ = weak_ui.upgrade_in_event_loop(move |ui| {
                    if gen_inner.load(Ordering::Acquire) == generation {
                        ui.global::<SettingsExtras>()
                            .set_automix_model_progress(pct);
                    }
                });
            })
            .await
            {
                Ok(_) | Err(beat_model::InstallError::Cancelled) => None,
                Err(err) => Some(err.to_string()),
            };
            // Always re-scan disk so models committed before failure or cancel stay active.
            let installed = tokio::task::spawn_blocking(beat_model::AutomixModels::installed)
                .await
                .unwrap_or_default();
            (installed, error)
        };
        let handle = self.spawn(work, move |app, (installed, error)| {
            if app.model_generation.load(Ordering::Acquire) != generation {
                return;
            }
            app.model_install.set(None);
            app.model_progress.set(None);
            app.settle_automix_models(installed, error.as_deref());
        });
        self.model_install.set(Some(handle));
    }

    /// Cancels an in-flight Automix model download and re-scans disk to preserve committed models.
    pub(super) fn cancel_automix_models_install(self: &Rc<Self>) {
        let generation = self.model_generation.fetch_add(1, Ordering::AcqRel) + 1;
        if let Some(handle) = self.model_install.take() {
            handle.abort();
        }
        if self.model_progress.replace(None).is_none() {
            return;
        }
        self.sync_automix_models_ui(None);
        let rescan = self.rt.spawn_blocking(beat_model::AutomixModels::installed);
        self.spawn(rescan, move |app, found| {
            if app.model_generation.load(Ordering::Acquire) == generation
                && app.model_progress.get().is_none()
                && !app.model_removing.get()
                && let Ok(installed) = found
            {
                app.settle_automix_models(installed, None);
            }
        });
    }

    /// Detaches and deletes all local Automix model weights, then settles to actual disk state.
    pub(super) fn remove_automix_models(self: &Rc<Self>) {
        if let Some(handle) = self.model_install.take() {
            handle.abort();
        }
        self.model_progress.set(None);
        let generation = self.model_generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.model_removing.set(true);
        *self.automix_models.borrow_mut() = beat_model::AutomixModels::default();
        let (old_beat, old_vocal) = self.detach_automix_trackers();
        self.sync_automix_models_ui(None);
        let remove = self.rt.spawn_blocking(move || {
            if let Some(t) = old_beat {
                t.retire_and_unload();
            }
            if let Some(t) = old_vocal {
                t.retire_and_unload();
            }
            let err = beat_model::AutomixModels::remove()
                .err()
                .map(|e| e.to_string());
            (beat_model::AutomixModels::installed(), err)
        });
        self.spawn(remove, move |app, result| {
            if app.model_generation.load(Ordering::Acquire) != generation {
                return;
            }
            app.model_removing.set(false);
            if let Ok((installed, err)) = result {
                if let Some(e) = &err {
                    log::warn!("could not remove Automix models: {e}");
                }
                app.settle_automix_models(installed, err.as_deref());
            }
        });
    }

    /// Enables or disables leading/trailing silence trimming.
    pub(super) fn set_skip_silence(&self, on: bool) {
        self.update_settings(|s| s.skip_silence = on);
        self.player.set_skip_silence(on);
    }

    fn toast(self: &Rc<Self>, message: impl Into<String>) {
        self.toast_with(message.into(), "");
    }

    /// `action` names a button on the toast, which runs `toast_acted`.
    fn toast_with(self: &Rc<Self>, message: String, action: &str) {
        // Its Undo goes with the toast it replaces.
        self.sponsor_undo.set(None);
        self.commit_undo();
        log::info!("{message}");
        let ui = self.ui();
        ui.set_toast(message.into());
        ui.set_toast_action(action.into());
        ui.set_toast_visible(true);
        self.after(&self.toast_timer, TOAST_FOR, |app| {
            app.ui().set_toast_visible(false);
            app.sponsor_undo.set(None);
            app.commit_undo();
        });
    }

    fn toast_acted(self: &Rc<Self>) {
        self.toast_timer.stop();
        self.ui().set_toast_visible(false);
        if let Some((generation, start)) = self.sponsor_undo.take() {
            self.undo_sponsor_skip(generation, start);
        } else {
            self.undo();
        }
    }

    /// The toast waits while the pointer is on it, then has its full time again.
    fn toast_hovered(&self, on: bool) {
        if on {
            self.toast_timer.stop();
        } else if self.ui().get_toast_visible() {
            self.toast_timer.restart();
        }
    }

    /// Too late for Undo; a toast the pointer was holding goes on its way, as
    /// its hover area goes with the button.
    fn drop_toast_action(&self) {
        let ui = self.ui();
        ui.set_toast_action(Default::default());
        if ui.get_toast_visible() && !self.toast_timer.running() {
            self.toast_timer.restart();
        }
    }

    /// Starts background work once the event loop runs.
    pub fn start(self: &Rc<Self>) {
        images::set_scale(self.ui().window().scale_factor());
        self.restore_session();
        // At once, from the copy kept however old, so the first plays leave them out.
        self.load_ai_artists(false);
        // Files deleted while the app was closed.
        self.local_files_changed();
        self.follow_automix_models();
        // Check off-thread which optional Automix neural models are installed.
        let model_gen = self.model_generation.load(Ordering::Acquire);
        let model_check = self.rt.spawn_blocking(beat_model::AutomixModels::installed);
        self.spawn(model_check, move |app, found| {
            if app.model_generation.load(Ordering::Acquire) == model_gen
                && app.model_progress.get().is_none()
                && !app.model_removing.get()
                && let Ok(installed) = found
            {
                app.settle_automix_models(installed, None);
            }
        });
        if self.is_playing_active() || self.ui().get_np_loading() || self.is_casting() {
            self.wake_tick();
        }

        let weak = self.ui.clone();
        self.eq_timer.start(TimerMode::Repeated, EQ_FRAME, move || {
            if let Some(ui) = weak.upgrade() {
                let api = ui.global::<ApiGlobal>();
                api.set_eq_phase(api.get_eq_phase().wrapping_add(1));
            }
        });
        self.sync_eq();

        // A stored cookie counts as signed in, so Home loads without waiting
        // for YouTube to confirm it.
        let signed_in = self.api.has_cookie();
        let brand_channel = self.api.is_brand_channel();
        {
            let mut state = self.state.borrow_mut();
            state.signed_in = signed_in;
            state.brand_channel = brand_channel;
        }
        self.ui().global::<ApiGlobal>().set_signed_in(signed_in);
        // Home, opened below, loads the account's picture, and the first
        // signed-in answer that comes back signed out has the cookie checked.
        self.watch_sign_in();
        if signed_in {
            // Last run's playlists and picture show while fresh ones load.
            self.show_library(settings::load_library());
            if let Some(url) = self.active_account_photo_url() {
                self.show_account_photo(url);
            }
            self.load_library();
            if let Some(id) = self.playing_id() {
                self.load_rating(id);
            }
        } else {
            self.list_library();
        }
        self.show_scrobbling();
        // Plays left over from a run that could not reach a service; skipped when starting offline.
        if !crate::platform::network::offline() {
            self.send_scrobbles();
        }
        self.watch_online();
        let start_route = self.state.borrow().settings.start_page.route();
        if should_refresh_account_on_start(signed_in, &start_route) {
            self.refresh_account(false);
        }
        self.navigate(start_route, false);
        self.arm_idle_trim();
        // Once at startup, then again on their timers for a copy left running.
        let weak = Rc::downgrade(self);
        self.show_notes_once_updated();
        Timer::single_shot(AFTER_STARTUP, move || {
            if let Some(app) = weak.upgrade() {
                app.check_for_update();
                app.renew_sign_in_when_due();
            }
        });
        let weak = Rc::downgrade(self);
        self.update_timer
            .start(TimerMode::Repeated, UPDATE_CHECK_EVERY, move || {
                if let Some(app) = weak.upgrade() {
                    app.check_for_update();
                }
            });
    }

    // Watches Windows connectivity hints to resume scrobbles, ratings, and artist art on reconnect.
    fn watch_online(self: &Rc<Self>) {
        let Some(online) = crate::platform::network::Online::watch() else {
            return;
        };
        let handle = self.spawn(online.back(), |app, ()| {
            app.online_watch.set(None);
            app.send_scrobbles();
            app.flush_deferred_rating();
            app.clear_skipped_artist_thumbnails();
            app.load_replays();
            app.watch_online();
        });
        if let Some(old) = self.online_watch.replace(Some(handle)) {
            old.abort();
        }
    }

    // Styles the title bar once the window exists without waking SMTC while paused.
    pub fn attach_window(self: &Rc<Self>) {
        if self.window_attached.replace(true) {
            return;
        }
        let ui = self.ui();
        self.apply_theme(&ui);
        self.attach_thumbbar(&ui);
    }

    // Lazily activates Windows SMTC the first time playback actually starts.
    fn ensure_media_controls(&self) {
        if self.media.borrow().is_some() || self.media_tried.get() {
            return;
        }
        let ui = self.ui();
        let window_handle = ui.window().window_handle();
        let Ok(handle) = window_handle.window_handle() else {
            return;
        };
        self.media_tried.set(true);
        let weak = self.ui.clone();
        let controls = Controls::new(handle, move |action| {
            let (name, value) = match action {
                Action::Play => ("play", 0.0),
                Action::Pause => ("pause", 0.0),
                Action::Next => ("next", 0.0),
                Action::Previous => ("previous", 0.0),
                Action::Stop => ("pause", 0.0),
                Action::SeekBy(by) => ("seek-by", by),
                Action::SeekTo(at) => ("seek-to", at),
                Action::Shuffle(on) => ("shuffle", f64::from(u8::from(on))),
                Action::Repeat(repeat) => ("repeat", f64::from(repeat.index())),
            };
            let _ = weak
                .upgrade_in_event_loop(move |ui| ui.invoke_media_action(name.into(), value as f32));
        });
        let created = controls.is_some();
        *self.media.borrow_mut() = controls;
        if created {
            self.show_media_modes();
            let current = self.state.borrow().queue.current().cloned();
            if let Some(track) = current {
                self.show_media_track(&track);
                self.update_media_state();
            }
        }
    }

    /// Tells Windows' media controls the shuffle and repeat settings; unchanged ones cost nothing.
    pub(super) fn show_media_modes(&self) {
        let (shuffle, repeat) = {
            let settings = &self.state.borrow().settings;
            (settings.shuffle, Repeat::from_index(settings.repeat))
        };
        if let Some(media) = self.media.borrow_mut().as_mut() {
            media.set_modes(shuffle, repeat);
        }
    }

    fn shutdown(&self, undo_wait: Duration) {
        self.idle_trim_timer.stop();
        self.related_timer.stop();
        self.media_flush_timer.stop();
        if let Some(handle) = self.online_watch.take() {
            handle.abort();
        }
        if let Some(handle) = self.model_install.take() {
            handle.abort();
        }
        self.settings_focus_timer.stop();
        for generation in [
            &self.settings_search_gen,
            &self.restore_generation,
            &self.picker_filter_gen,
            &self.folder_filter_gen,
        ] {
            browse::row_search::next_gen(generation);
        }
        if self.screen_awake.replace(false) {
            // always release the Win32 display wake lock before exiting
            crate::platform::keep_screen_on(false);
        }
        self.disarm_downloads_online_wait();
        self.media_thumb_gen
            .set(self.media_thumb_gen.get().wrapping_add(1));
        self.media.borrow_mut().take();
        // Windows would leave the icon until the pointer passes over it.
        if let Some(tray) = self.tray.get() {
            tray.set_visible(false);
            crate::platform::hotkeys::unregister(tray.hwnd());
        }
        self.persist();
        self.shutdown_cast();
        self.presence.shutdown();
        self.commit_undo_on_exit(undo_wait);
        crate::streams::evict_po_tokens();
        crate::streams::evict_solver();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eq_timer_runs_only_for_active_local_playback_on_visible_screen() {
        assert!(eq_timer_should_run(false, true, true, false, false));
        assert!(eq_timer_should_run(false, true, true, true, true));
        // stops while casting, buffering/paused/idle, hidden, or covered by full player without drawer
        assert!(!eq_timer_should_run(true, true, true, false, false));
        assert!(!eq_timer_should_run(false, false, true, false, false));
        assert!(!eq_timer_should_run(false, true, false, false, false));
        assert!(!eq_timer_should_run(false, true, true, true, false));
    }

    #[test]
    fn start_refreshes_account_only_when_signed_in_off_home() {
        assert!(!should_refresh_account_on_start(true, &Route::Home));
        assert!(!should_refresh_account_on_start(false, &Route::Home));
        assert!(!should_refresh_account_on_start(false, &Route::Library));
        assert!(should_refresh_account_on_start(true, &Route::Explore));
        assert!(should_refresh_account_on_start(true, &Route::Library));
        assert!(should_refresh_account_on_start(true, &Route::History));
        assert!(should_refresh_account_on_start(true, &Route::Downloads));
        assert!(should_refresh_account_on_start(true, &Route::LocalFiles));
    }

    #[test]
    fn automix_model_ui_state_covers_all_four_states_and_details() {
        let empty = beat_model::AutomixModels::default();
        assert_eq!(automix_model_ui_state(&empty, None), 0);
        assert_eq!(automix_model_ui_state(&empty, Some(0.25)), 1);
        assert!(automix_model_detail(&empty).contains("download"));

        let partial = beat_model::AutomixModels {
            beats: Some("beats.bin".into()),
            events: None,
            vocals: None,
        };
        assert_eq!(automix_model_ui_state(&partial, None), 2);
        assert_eq!(automix_model_ui_state(&partial, Some(0.5)), 1);
        assert!(automix_model_detail(&partial).contains("Update available"));

        let complete = beat_model::AutomixModels {
            beats: Some("beats.bin".into()),
            events: Some("events.bin".into()),
            vocals: Some("vocals.bin".into()),
        };
        assert_eq!(automix_model_ui_state(&complete, None), 3);
        assert!(!automix_model_detail(&complete).contains("download"));
    }
}
