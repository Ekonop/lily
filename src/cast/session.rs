//! Cast V2 TLS session actor over native Windows SChannel with heartbeats, rejoin, and queue control

use std::{
    collections::{HashMap, VecDeque},
    net::IpAddr,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use serde_json::{Map, Value as Json, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadHalf, WriteHalf},
    net::TcpStream,
    sync::{mpsc, oneshot, watch},
    time::MissedTickBehavior,
};

use super::{
    mdns::{CastDevice, is_local_ip},
    message::{
        CastItem, CastMediaState, CastMediaStatus, CastMessage, CastReceiverStatus, CastVolume,
        RECEIVER, ns, queue_load_json, refused_request, typed,
    },
};
use crate::i18n::tr;

const DEFAULT_MEDIA_RECEIVER: &str = "CC1AD845";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Receivers drop a sender after roughly 10s without a PING.
const HEARTBEAT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const MISSED_BEATS: u32 = 3;
const LAUNCH_WAIT: Duration = Duration::from_secs(20);
const REPLY_WAIT: Duration = Duration::from_secs(3);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);
const CMD_BUFFER: usize = 64;
const UPDATE_BUFFER: usize = 8;

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

/// Sets the close signal once; later calls keep the first choice of stopping the app.
fn signal_close(tx: &watch::Sender<Option<bool>>, stopping_app: bool) {
    tx.send_if_modified(|cur| {
        let unset = cur.is_none();
        if unset {
            *cur = Some(stopping_app);
        }
        unset
    });
}

fn unreachable_error() -> String {
    tr!("Couldn't reach the Cast device.").to_owned()
}

fn not_launched_error() -> String {
    tr!("The Cast device didn't open its player.").to_owned()
}

#[derive(Debug, Clone, PartialEq)]
pub enum CastUpdate {
    Media(CastMediaStatus),
    Volume(CastVolume),
    Cleared,
    Failed { jump: bool },
}

#[derive(Default)]
struct MediaGate {
    load_epoch: u64,
    has_session: bool,
}

fn lock_gate(gate: &Mutex<MediaGate>) -> MutexGuard<'_, MediaGate> {
    gate.lock().unwrap_or_else(PoisonError::into_inner)
}

enum Command {
    Load {
        epoch: u64,
        items: Vec<CastItem>,
        position: f64,
        playing: bool,
    },
    Append(Vec<CastItem>),
    Remove(Vec<i64>),
    Jump {
        item_id: i64,
        position: f64,
    },
    ItemIds(oneshot::Sender<Option<Vec<i64>>>),
    SetPlaying(bool),
    Seek(f64),
    SetVolume(CastVolume),
}

#[derive(Clone)]
pub struct CastSession {
    id: u64,
    app_session: Arc<OnceLock<String>>,
    media_gate: Arc<Mutex<MediaGate>>,
    cmd_tx: mpsc::Sender<Command>,
    close_tx: watch::Sender<Option<bool>>,
}

impl CastSession {
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn app_session(&self) -> Option<String> {
        self.app_session.get().cloned()
    }

    pub async fn open(
        device: &CastDevice,
        rejoining: Option<String>,
    ) -> Result<(Self, mpsc::Receiver<CastUpdate>), String> {
        // link-local IPv6 needs a scope id that discovery doesn't keep
        let link_local = matches!(device.addr, IpAddr::V6(v6) if v6.is_unicast_link_local());
        if device.port == 0 || !is_local_ip(device.addr) || link_local {
            return Err(unreachable_error());
        }
        let connect = async {
            let tcp = TcpStream::connect((device.addr, device.port)).await.ok()?;
            let _ = tcp.set_nodelay(true);
            // Cast receivers use self-signed certs on LAN IPs; SNI is disabled to satisfy SChannel RFC 6066 checks
            let raw = native_tls::TlsConnector::builder()
                .danger_accept_invalid_certs(true)
                .danger_accept_invalid_hostnames(true)
                .use_sni(false)
                .build()
                .ok()?;
            let connector = tokio_native_tls::TlsConnector::from(raw);
            connector.connect("", tcp).await.ok()
        };
        let tls = tokio::time::timeout(CONNECT_TIMEOUT, connect)
            .await
            .ok()
            .flatten()
            .ok_or_else(unreachable_error)?;
        open_stream(tls, rejoining, HEARTBEAT, WRITE_TIMEOUT, LAUNCH_WAIT).await
    }

    pub fn load(&self, items: Vec<CastItem>, position: f64, playing: bool) {
        if self.close_tx.borrow().is_some() {
            return;
        }
        let mut gate = lock_gate(&self.media_gate);
        let epoch = gate.load_epoch.wrapping_add(1);
        if self
            .cmd_tx
            .try_send(Command::Load {
                epoch,
                items,
                position,
                playing,
            })
            .is_ok()
        {
            gate.load_epoch = epoch;
            gate.has_session = false;
        }
    }

    fn try_send_media(&self, cmd: Command) -> bool {
        if self.close_tx.borrow().is_some() {
            return false;
        }
        let gate = lock_gate(&self.media_gate);
        if !gate.has_session {
            return false;
        }
        self.cmd_tx.try_send(cmd).is_ok()
    }

    pub fn append(&self, items: Vec<CastItem>) -> bool {
        self.try_send_media(Command::Append(items))
    }

    pub fn remove(&self, item_ids: Vec<i64>) -> bool {
        self.try_send_media(Command::Remove(item_ids))
    }

    pub fn jump(&self, item_id: i64, position: f64) -> bool {
        self.try_send_media(Command::Jump { item_id, position })
    }

    pub async fn item_ids(&self) -> Option<Vec<i64>> {
        if self.close_tx.borrow().is_some() {
            return None;
        }
        let (tx, rx) = oneshot::channel();
        if self.cmd_tx.try_send(Command::ItemIds(tx)).is_err() {
            return None;
        }
        tokio::time::timeout(REPLY_WAIT, rx)
            .await
            .ok()
            .and_then(Result::ok)
            .flatten()
    }

    pub fn set_playing(&self, playing: bool) {
        if self.close_tx.borrow().is_none() {
            let _ = self.cmd_tx.try_send(Command::SetPlaying(playing));
        }
    }

    pub fn seek(&self, position: f64) {
        if self.close_tx.borrow().is_none() {
            let _ = self.cmd_tx.try_send(Command::Seek(position));
        }
    }

    pub fn set_volume(&self, volume: CastVolume) {
        if self.close_tx.borrow().is_none() {
            let _ = self.cmd_tx.try_send(Command::SetVolume(volume));
        }
    }

    pub fn close(&self, stopping_app: bool) {
        lock_gate(&self.media_gate).has_session = false;
        signal_close(&self.close_tx, stopping_app);
    }
}

struct LaunchGuard {
    close_tx: Option<watch::Sender<Option<bool>>>,
    stopping_app: bool,
}

impl Drop for LaunchGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.close_tx.take() {
            signal_close(&tx, self.stopping_app);
        }
    }
}

async fn open_stream<S>(
    stream: S,
    rejoining: Option<String>,
    heartbeat_every: Duration,
    write_timeout: Duration,
    launch_wait: Duration,
) -> Result<(CastSession, mpsc::Receiver<CastUpdate>), String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
    let app_session = Arc::new(OnceLock::new());
    let media_gate = Arc::new(Mutex::new(MediaGate::default()));
    let (cmd_tx, cmd_rx) = mpsc::channel(CMD_BUFFER);
    let (close_tx, close_rx) = watch::channel(None);
    let (updates_tx, updates_rx) = mpsc::channel(UPDATE_BUFFER);
    let (launch_tx, launch_rx) = oneshot::channel();
    let stopping_app = rejoining.is_none();

    let (read_half, write_half) = tokio::io::split(stream);
    let actor = Actor::new(
        write_half,
        write_timeout,
        rejoining,
        Arc::clone(&app_session),
        Arc::clone(&media_gate),
        Some(launch_tx),
    );
    tokio::spawn(run_actor(
        actor,
        FrameReader::new(BufReader::new(read_half)),
        cmd_rx,
        close_rx,
        updates_tx,
        heartbeat_every,
    ));

    let mut guard = LaunchGuard {
        close_tx: Some(close_tx.clone()),
        stopping_app,
    };
    match tokio::time::timeout(launch_wait, launch_rx).await {
        Ok(Ok(Ok(()))) => {
            guard.close_tx = None;
            Ok((
                CastSession {
                    id,
                    app_session,
                    media_gate,
                    cmd_tx,
                    close_tx,
                },
                updates_rx,
            ))
        }
        Ok(Ok(Err(err))) => Err(err),
        Ok(Err(_)) => Err(unreachable_error()),
        Err(_) => Err(not_launched_error()),
    }
}

/// Keeps partial header/body reads in its own state so they survive `select!` cancellation.
struct FrameReader<R> {
    reader: R,
    header: [u8; 4],
    header_pos: usize,
    body: Vec<u8>,
    body_pos: usize,
    body_len: usize,
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    fn new(reader: R) -> Self {
        Self {
            reader,
            header: [0; 4],
            header_pos: 0,
            body: Vec::new(),
            body_pos: 0,
            body_len: 0,
        }
    }

    async fn next_message(&mut self) -> Option<CastMessage> {
        loop {
            if self.body_len == 0 {
                while self.header_pos < 4 {
                    let n = self
                        .reader
                        .read(&mut self.header[self.header_pos..])
                        .await
                        .ok()?;
                    if n == 0 {
                        return None;
                    }
                    self.header_pos += n;
                }
                let len = CastMessage::length_of_header(&self.header)?;
                self.body_len = len;
                self.body_pos = 0;
                if self.body.len() < len {
                    self.body.resize(len, 0);
                }
            }
            while self.body_pos < self.body_len {
                let n = self
                    .reader
                    .read(&mut self.body[self.body_pos..self.body_len])
                    .await
                    .ok()?;
                if n == 0 {
                    return None;
                }
                self.body_pos += n;
            }
            let decoded = CastMessage::decode(&self.body[..self.body_len]);
            self.header_pos = 0;
            self.body_pos = 0;
            self.body_len = 0;
            if let Some(msg) = decoded {
                return Some(msg);
            }
        }
    }
}

struct Actor<W> {
    writer: W,
    write_timeout: Duration,
    rejoining: Option<String>,
    app_session: Arc<OnceLock<String>>,
    media_gate: Arc<Mutex<MediaGate>>,
    applied_epoch: u64,
    awaiting_rejoin_status: bool,
    transport: Option<String>,
    media_session: Option<i64>,
    requests: i64,
    /// Binding waits for the status answering our LAUNCH or GET_STATUS.
    launch_request: Option<i64>,
    load_request: Option<i64>,
    /// The first item of the last load, read only while `load_request` is pending.
    load_item: Option<CastItem>,
    jump_request: Option<i64>,
    /// The media session a pending load replaces, whose late statuses are ignored.
    replaced_session: Option<i64>,
    wanted: Option<bool>,
    /// Seek requested before the receiver named a media session, flushed on `MEDIA_STATUS`.
    seek_wanted: Option<f64>,
    asked: HashMap<i64, oneshot::Sender<Option<Vec<i64>>>>,
    unanswered: u32,
    launch_tx: Option<oneshot::Sender<Result<(), String>>>,
    pending: VecDeque<CastUpdate>,
    broken: bool,
}

async fn run_actor<S>(
    mut actor: Actor<WriteHalf<S>>,
    mut reader: FrameReader<BufReader<ReadHalf<S>>>,
    mut cmd_rx: mpsc::Receiver<Command>,
    mut close_rx: watch::Receiver<Option<bool>>,
    updates_tx: mpsc::Sender<CastUpdate>,
    heartbeat_every: Duration,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    actor.start_handshake().await;
    if actor.broken {
        drop(cmd_rx);
        actor.finish(false).await;
        return;
    }
    let close_stop = *close_rx.borrow();
    if let Some(stop) = close_stop {
        drop(cmd_rx);
        actor.finish(stop).await;
        return;
    }

    // delay missed ticks so waking from Windows sleep doesn't burst 3 missed pings at once
    let mut heartbeat = tokio::time::interval_at(
        tokio::time::Instant::now() + heartbeat_every,
        heartbeat_every,
    );
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        if actor.broken || close_rx.borrow().is_some() {
            break;
        }
        let has_pending = !actor.pending.is_empty();
        tokio::select! {
            msg = reader.next_message() => {
                match msg {
                    Some(message) => {
                        if !actor.handle(message, &updates_tx).await {
                            break;
                        }
                    }
                    None => {
                        actor.broken = true;
                        break;
                    }
                }
            }
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(cmd) => actor.execute(cmd, &updates_tx).await,
                    None => break,
                }
            }
            changed = close_rx.changed() => {
                if changed.is_err() || close_rx.borrow().is_some() {
                    break;
                }
            }
            _ = heartbeat.tick() => {
                if !actor.beat().await {
                    break;
                }
            }
            permit = updates_tx.reserve(), if has_pending => {
                match permit {
                    Ok(permit) => {
                        if let Some(update) = actor.pending.pop_front() {
                            permit.send(update);
                        }
                    }
                    Err(_) => actor.pending.clear(),
                }
            }
        }
    }
    drop(cmd_rx);
    let stopping_app = close_rx.borrow().unwrap_or(false);
    actor.finish(stopping_app).await;
}

impl<W: AsyncWrite + Unpin> Actor<W> {
    fn new(
        writer: W,
        write_timeout: Duration,
        rejoining: Option<String>,
        app_session: Arc<OnceLock<String>>,
        media_gate: Arc<Mutex<MediaGate>>,
        launch_tx: Option<oneshot::Sender<Result<(), String>>>,
    ) -> Self {
        Self {
            writer,
            write_timeout,
            rejoining,
            app_session,
            media_gate,
            applied_epoch: 0,
            awaiting_rejoin_status: false,
            transport: None,
            media_session: None,
            requests: 0,
            launch_request: None,
            load_request: None,
            load_item: None,
            jump_request: None,
            replaced_session: None,
            wanted: None,
            seek_wanted: None,
            asked: HashMap::new(),
            unanswered: 0,
            launch_tx,
            pending: VecDeque::new(),
            broken: false,
        }
    }

    fn set_media_session(&mut self, session: Option<i64>) {
        self.media_session = session;
        let mut gate = lock_gate(&self.media_gate);
        gate.has_session = session.is_some() && self.applied_epoch == gate.load_epoch;
    }

    async fn start_handshake(&mut self) {
        if !self.write_raw(CastMessage::connect_frame()).await {
            return;
        }
        let open_cmd = if self.rejoining.is_none() {
            let mut launch = typed("LAUNCH");
            launch.insert("appId".into(), Json::String(DEFAULT_MEDIA_RECEIVER.into()));
            launch
        } else {
            typed("GET_STATUS")
        };
        self.launch_request = self.request(ns::RECEIVER, open_cmd, RECEIVER).await;
    }

    async fn execute(&mut self, cmd: Command, updates_tx: &mpsc::Sender<CastUpdate>) {
        match cmd {
            Command::Load {
                epoch,
                items,
                position,
                playing,
            } => {
                self.applied_epoch = epoch;
                self.awaiting_rejoin_status = false;
                self.replaced_session = self.media_session.or(self.replaced_session);
                self.set_media_session(None);
                self.wanted = None;
                self.seek_wanted = None;
                self.jump_request = None;
                let Some(transport) = self.transport.clone() else {
                    return;
                };
                let body = queue_load_json(&items, position, playing);
                self.load_request = self.request(ns::MEDIA, body, &transport).await;
                // The load starts at index 0.
                self.load_item = items.into_iter().next();
                if self.load_request.is_none() && !self.broken {
                    self.replaced_session = None;
                    self.emit(updates_tx, CastUpdate::Failed { jump: false });
                }
            }
            Command::Append(items) => {
                let list: Vec<Json> = items.iter().map(|item| item.json(true)).collect();
                let mut body = typed("QUEUE_INSERT");
                body.insert("items".into(), Json::Array(list));
                let _ = self.send_media(body).await;
            }
            Command::Remove(item_ids) => {
                let mut body = typed("QUEUE_REMOVE");
                body.insert("itemIds".into(), json!(item_ids));
                let _ = self.send_media(body).await;
            }
            Command::Jump { item_id, position } => {
                let mut body = typed("QUEUE_UPDATE");
                body.insert("currentItemId".into(), json!(item_id));
                body.insert("currentTime".into(), json!(position));
                self.jump_request = self.send_media(body).await;
                if self.jump_request.is_none() && !self.broken {
                    self.emit(updates_tx, CastUpdate::Failed { jump: true });
                }
            }
            Command::ItemIds(reply) => {
                self.asked.retain(|_, waiter| !waiter.is_closed());
                match self.send_media(typed("QUEUE_GET_ITEM_IDS")).await {
                    Some(req) => {
                        self.asked.insert(req, reply);
                    }
                    None => {
                        let _ = reply.send(None);
                    }
                }
            }
            Command::SetPlaying(playing) => self.set_playing(playing).await,
            Command::Seek(position) => self.seek_media(position).await,
            Command::SetVolume(volume) => {
                let mut body = typed("SET_VOLUME");
                body.insert(
                    "volume".into(),
                    json!({ "level": volume.level, "muted": volume.muted }),
                );
                let _ = self.request(ns::RECEIVER, body, RECEIVER).await;
            }
        }
    }

    async fn set_playing(&mut self, playing: bool) {
        let kind = if playing { "PLAY" } else { "PAUSE" };
        if self.send_media(typed(kind)).await.is_some() {
            self.wanted = None;
        } else {
            self.wanted = Some(playing);
        }
    }

    async fn seek_media(&mut self, position: f64) {
        let mut body = typed("SEEK");
        body.insert("currentTime".into(), json!(position));
        if self.send_media(body).await.is_some() {
            self.seek_wanted = None;
        } else {
            self.seek_wanted = Some(position);
        }
    }

    /// Drops the session once 3 consecutive PINGs go unanswered.
    async fn beat(&mut self) -> bool {
        if self.unanswered >= MISSED_BEATS {
            return false;
        }
        if !self.write_raw(CastMessage::ping_frame()).await {
            return false;
        }
        self.unanswered += 1;
        true
    }

    async fn handle(
        &mut self,
        message: CastMessage,
        updates_tx: &mpsc::Sender<CastUpdate>,
    ) -> bool {
        self.unanswered = 0;
        // Fast-path heartbeat frames to avoid JSON parsing on every 5 s PING/PONG.
        if message.namespace == ns::HEARTBEAT {
            if message.payload.contains("\"PING\"") {
                return if message.source == RECEIVER {
                    self.write_raw(CastMessage::pong_frame()).await
                } else {
                    self.send(ns::HEARTBEAT, typed("PONG"), &message.source)
                        .await
                };
            }
            return true;
        }
        let Some(object) = message.object() else {
            return true;
        };
        let Some(kind) = object.get("type").and_then(Json::as_str) else {
            return true;
        };
        let request = object.get("requestId").and_then(Json::as_i64);
        match (message.namespace.as_str(), kind) {
            (ns::RECEIVER, "RECEIVER_STATUS") => {
                if request.is_some() && request == self.launch_request {
                    self.launch_request = None;
                }
                if let Some(status) = CastReceiverStatus::parse(&object) {
                    return self.receiver_changed(status, updates_tx).await;
                }
            }
            (ns::RECEIVER, "LAUNCH_ERROR") => {
                self.fail_launch();
                return false;
            }
            (ns::MEDIA, "MEDIA_STATUS") => {
                if let Some(status) = CastMediaStatus::parse(&object) {
                    let answers_load = request.is_some() && request == self.load_request;
                    let loading = self.load_request.and(self.load_item.as_ref());
                    if !adopts_session(&status, self.replaced_session, answers_load, loading) {
                        return !self.broken;
                    }
                    if answers_load {
                        self.load_request = None;
                        self.load_item = None;
                    }
                    self.replaced_session = None;
                    self.awaiting_rejoin_status = false;
                    self.set_media_session(Some(status.session));
                    if let Some(playing) = self.wanted.take() {
                        self.set_playing(playing).await;
                    }
                    if let Some(position) = self.seek_wanted.take() {
                        self.seek_media(position).await;
                    }
                    if !self.broken {
                        self.emit(updates_tx, CastUpdate::Media(status));
                    }
                } else if object
                    .get("status")
                    .and_then(Json::as_array)
                    .is_some_and(Vec::is_empty)
                {
                    let was_active = self.media_session.is_some();
                    let was_rejoin = std::mem::take(&mut self.awaiting_rejoin_status);
                    self.set_media_session(None);
                    if was_active || was_rejoin {
                        self.wanted = None;
                        self.seek_wanted = None;
                        self.emit(updates_tx, CastUpdate::Cleared);
                    }
                }
            }
            (ns::MEDIA, "QUEUE_ITEM_IDS") => {
                if let Some(req) = request {
                    let ids = object
                        .get("itemIds")
                        .and_then(Json::as_array)
                        .and_then(|arr| arr.iter().map(Json::as_i64).collect::<Option<Vec<i64>>>());
                    if let Some(waiter) = self.asked.remove(&req) {
                        let _ = waiter.send(ids);
                    }
                }
            }
            (ns::MEDIA, _) => {
                if let Some(req) = refused_request(&object) {
                    if let Some(waiter) = self.asked.remove(&req) {
                        let _ = waiter.send(None);
                    }
                    if self.load_request == Some(req) {
                        // the old media keeps playing, so its statuses count again
                        self.load_request = None;
                        self.load_item = None;
                        self.replaced_session = None;
                        self.emit(updates_tx, CastUpdate::Failed { jump: false });
                    } else if self.jump_request == Some(req) {
                        self.jump_request = None;
                        self.emit(updates_tx, CastUpdate::Failed { jump: true });
                    }
                }
            }
            (ns::CONNECTION, "CLOSE")
                if self.transport.as_deref() == Some(message.source.as_str()) =>
            {
                return false;
            }
            _ => {}
        }
        !self.broken
    }

    async fn receiver_changed(
        &mut self,
        status: CastReceiverStatus,
        updates_tx: &mpsc::Sender<CastUpdate>,
    ) -> bool {
        if let Some(volume) = status.volume {
            self.emit(updates_tx, CastUpdate::Volume(volume));
        }
        if let Some(current) = self.app_session.get() {
            // another sender took over or someone closed the TV player
            if !status.apps.iter().any(|app| app.session == *current) {
                return false;
            }
        } else if self.launch_request.is_none() {
            let matched = status.apps.iter().find(|app| match &self.rejoining {
                Some(target) => app.session == *target,
                None => app.id == DEFAULT_MEDIA_RECEIVER,
            });
            if let Some(app) = matched {
                let _ = self.app_session.set(app.session.clone());
                self.transport = Some(app.transport.clone());
                if !self
                    .send(ns::CONNECTION, typed("CONNECT"), &app.transport)
                    .await
                {
                    return false;
                }
                if self.rejoining.is_some() {
                    if self
                        .request(ns::MEDIA, typed("GET_STATUS"), &app.transport)
                        .await
                        .is_none()
                    {
                        return false;
                    }
                    self.awaiting_rejoin_status = true;
                }
                if let Some(tx) = self.launch_tx.take() {
                    let _ = tx.send(Ok(()));
                }
            } else if self.rejoining.is_some() {
                self.fail_launch();
                return false;
            }
        }
        true
    }

    fn fail_launch(&mut self) {
        if let Some(tx) = self.launch_tx.take() {
            let _ = tx.send(Err(not_launched_error()));
        }
    }

    /// Never blocks the actor; when the UI stalls, older statuses go before `Cleared` or `Failed`.
    fn emit(&mut self, updates_tx: &mpsc::Sender<CastUpdate>, update: CastUpdate) {
        if self.pending.is_empty() {
            match updates_tx.try_send(update) {
                Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => return,
                Err(mpsc::error::TrySendError::Full(u)) => {
                    self.pending.push_back(u);
                    return;
                }
            }
        }
        if self.pending.len() >= UPDATE_BUFFER {
            let oldest = self
                .pending
                .iter()
                .position(|u| matches!(u, CastUpdate::Media(_) | CastUpdate::Volume(_)))
                .unwrap_or(0);
            self.pending.remove(oldest);
        }
        self.pending.push_back(update);
    }

    async fn send_media(&mut self, mut body: Map<String, Json>) -> Option<i64> {
        let transport = self.transport.clone()?;
        let media_session = self.media_session?;
        body.insert("mediaSessionId".into(), json!(media_session));
        self.request(ns::MEDIA, body, &transport).await
    }

    async fn request(
        &mut self,
        namespace: &str,
        mut body: Map<String, Json>,
        destination: &str,
    ) -> Option<i64> {
        let id = self.number(&mut body);
        self.send(namespace, body, destination).await.then_some(id)
    }

    /// Gives `body` the next request id.
    fn number(&mut self, body: &mut Map<String, Json>) -> i64 {
        self.requests += 1;
        body.insert("requestId".into(), json!(self.requests));
        self.requests
    }

    async fn write_raw(&mut self, bytes: &[u8]) -> bool {
        let write = async {
            self.writer.write_all(bytes).await?;
            self.writer.flush().await
        };
        if !matches!(
            tokio::time::timeout(self.write_timeout, write).await,
            Ok(Ok(()))
        ) {
            self.broken = true;
            return false;
        }
        true
    }

    async fn send(&mut self, namespace: &str, body: Map<String, Json>, destination: &str) -> bool {
        let payload = Json::Object(body).to_string();
        let Some(frame) = CastMessage::new(destination, namespace, payload).framed() else {
            return false;
        };
        self.write_raw(&frame).await
    }

    async fn finish(mut self, stopping_app: bool) {
        self.set_media_session(None);
        if !self.broken {
            let mut batch = Vec::with_capacity(256);
            if stopping_app && let Some(app_session) = self.app_session.get().cloned() {
                let mut stop = typed("STOP");
                self.number(&mut stop);
                stop.insert("sessionId".into(), Json::String(app_session));
                if let Some(frame) =
                    CastMessage::new(RECEIVER, ns::RECEIVER, Json::Object(stop).to_string())
                        .framed()
                {
                    batch.extend_from_slice(&frame);
                }
            }
            if let Some(transport) = self.transport.clone()
                && let Some(frame) =
                    CastMessage::new(&transport, ns::CONNECTION, r#"{"type":"CLOSE"}"#).framed()
            {
                batch.extend_from_slice(&frame);
            }
            let teardown = async {
                if !batch.is_empty() {
                    let _ = self.writer.write_all(&batch).await;
                    let _ = self.writer.flush().await;
                }
                let _ = self.writer.shutdown().await;
            };
            let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, teardown).await;
        }
        if let Some(tx) = self.launch_tx.take() {
            let _ = tx.send(Err(unreachable_error()));
        }
        for (_, waiter) in self.asked.drain() {
            let _ = waiter.send(None);
        }
    }
}

/// Accepts `status` unless it is a stale update for a replaced session: one not playing,
/// or one still naming the old media while `loading` is pending.
fn adopts_session(
    status: &CastMediaStatus,
    replaced_session: Option<i64>,
    answers_load: bool,
    loading: Option<&CastItem>,
) -> bool {
    let playing = matches!(
        status.state,
        CastMediaState::Playing | CastMediaState::Buffering
    );
    answers_load
        || replaced_session != Some(status.session)
        || (playing && loading.is_none_or(|item| item.is_current(status)))
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    use super::*;
    use crate::api::Track;
    use crate::cast::message::{CastIdleReason, CastMediaState, SENDER};
    use crate::streams::ResolvedStream;

    async fn peer_read(peer: &mut tokio::io::DuplexStream) -> Option<CastMessage> {
        let mut header = [0u8; 4];
        peer.read_exact(&mut header).await.ok()?;
        let len = CastMessage::length_of_header(&header)?;
        let mut body = vec![0u8; len];
        peer.read_exact(&mut body).await.ok()?;
        CastMessage::decode(&body)
    }

    async fn peer_send(
        peer: &mut tokio::io::DuplexStream,
        source: &str,
        namespace: &str,
        payload: &str,
    ) {
        let frame = CastMessage::with_source(source, SENDER, namespace, payload)
            .framed()
            .expect("small frame");
        peer.write_all(&frame).await.expect("peer write");
        peer.flush().await.expect("peer flush");
    }

    fn sample_item() -> CastItem {
        let track = Track {
            id: "aaaaaaaaaaa".into(),
            title: "Song".into(),
            duration: Some(180),
            ..Default::default()
        };
        let stream = ResolvedStream {
            url: "https://rr1---sn-x.googlevideo.com/videoplayback?id=1".into(),
            codec: "Opus".into(),
            ..Default::default()
        };
        CastItem::new(&track, &stream).expect("valid item")
    }

    #[tokio::test]
    async fn rejects_non_local_ip_and_port_zero_before_connecting() {
        let public = CastDevice {
            id: "pub".into(),
            name: "Public".into(),
            model: None,
            addr: IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
            port: 8009,
        };
        assert_eq!(
            CastSession::open(&public, None).await.err(),
            Some(unreachable_error())
        );

        let port_zero = CastDevice {
            id: "zero".into(),
            name: "Zero".into(),
            model: None,
            addr: IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20)),
            port: 0,
        };
        assert_eq!(
            CastSession::open(&port_zero, None).await.err(),
            Some(unreachable_error())
        );

        let link_local = CastDevice {
            id: "ll".into(),
            name: "Link-local".into(),
            model: None,
            addr: IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1)),
            port: 8009,
        };
        assert_eq!(
            CastSession::open(&link_local, None).await.err(),
            Some(unreachable_error())
        );
    }

    #[tokio::test]
    async fn fresh_launch_sends_connect_and_launch_and_emits_volume() {
        let (client, mut peer) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move {
            let c = peer_read(&mut peer).await.expect("connect");
            assert_eq!(c.namespace, ns::CONNECTION);
            assert_eq!(c.destination, RECEIVER);
            assert_eq!(c.object().unwrap()["type"], "CONNECT");

            let l = peer_read(&mut peer).await.expect("launch");
            assert_eq!(l.namespace, ns::RECEIVER);
            assert_eq!(l.object().unwrap()["type"], "LAUNCH");
            assert_eq!(l.object().unwrap()["appId"], DEFAULT_MEDIA_RECEIVER);

            // a broadcast from before our LAUNCH landed must not bind another sender's player
            peer_send(
                &mut peer,
                RECEIVER,
                ns::RECEIVER,
                r#"{"type":"RECEIVER_STATUS","requestId":0,"status":{"applications":[{"appId":"CC1AD845","sessionId":"old","transportId":"web-0"}]}}"#,
            )
            .await;

            peer_send(
                &mut peer,
                RECEIVER,
                ns::RECEIVER,
                r#"{"type":"RECEIVER_STATUS","requestId":1,"status":{"applications":[{"appId":"CC1AD845","sessionId":"sess-1","transportId":"web-9"}],"volume":{"level":0.5,"muted":false}}}"#,
            )
            .await;

            let app_conn = peer_read(&mut peer).await.expect("app connect");
            assert_eq!(app_conn.namespace, ns::CONNECTION);
            assert_eq!(app_conn.destination, "web-9");
            peer
        });

        let (session, mut updates) =
            open_stream(client, None, HEARTBEAT, WRITE_TIMEOUT, LAUNCH_WAIT)
                .await
                .expect("launch succeeds");
        assert!(session.id() > 0);
        assert_eq!(session.app_session().as_deref(), Some("sess-1"));
        assert_eq!(
            updates.recv().await,
            Some(CastUpdate::Volume(CastVolume {
                level: 0.5,
                muted: false,
            }))
        );

        let mut peer = server.await.expect("server ok");
        session.close(true);
        let stop = peer_read(&mut peer).await.expect("stop");
        assert_eq!(stop.namespace, ns::RECEIVER);
        assert_eq!(stop.object().unwrap()["type"], "STOP");
        assert_eq!(stop.object().unwrap()["sessionId"], "sess-1");

        let close = peer_read(&mut peer).await.expect("close");
        assert_eq!(close.namespace, ns::CONNECTION);
        assert_eq!(close.destination, "web-9");
        assert_eq!(close.object().unwrap()["type"], "CLOSE");

        // second close is a no-op
        session.close(true);
        assert_eq!(updates.recv().await, None);
    }

    #[tokio::test]
    async fn rejoin_matches_existing_session_and_leaves_app_alone_on_mismatch() {
        // matching rejoin sends GET_STATUS, connects to transport, and requests MEDIA GET_STATUS
        let (client, mut peer) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move {
            let _ = peer_read(&mut peer).await.expect("connect");
            let get = peer_read(&mut peer).await.expect("get status");
            assert_eq!(get.object().unwrap()["type"], "GET_STATUS");

            peer_send(
                &mut peer,
                RECEIVER,
                ns::RECEIVER,
                r#"{"type":"RECEIVER_STATUS","requestId":1,"status":{"applications":[{"appId":"CC1AD845","sessionId":"sess-7","transportId":"web-2"}]}}"#,
            )
            .await;

            let app_conn = peer_read(&mut peer).await.expect("transport connect");
            assert_eq!(app_conn.destination, "web-2");
            let media_get = peer_read(&mut peer).await.expect("media get status");
            assert_eq!(media_get.namespace, ns::MEDIA);
            assert_eq!(media_get.destination, "web-2");
            assert_eq!(media_get.object().unwrap()["type"], "GET_STATUS");
            peer
        });
        let (session, _rx) = open_stream(
            client,
            Some("sess-7".into()),
            HEARTBEAT,
            WRITE_TIMEOUT,
            LAUNCH_WAIT,
        )
        .await
        .expect("rejoin succeeds");
        assert_eq!(session.app_session().as_deref(), Some("sess-7"));
        let mut peer = server.await.expect("server ok");
        session.close(false);
        let close = peer_read(&mut peer).await.expect("close without stop");
        assert_eq!(close.namespace, ns::CONNECTION);
        assert_eq!(close.object().unwrap()["type"], "CLOSE");

        // mismatched rejoin fails immediately and never sends STOP
        let (client2, mut peer2) = tokio::io::duplex(64 * 1024);
        let server2 = tokio::spawn(async move {
            let _ = peer_read(&mut peer2).await;
            let _ = peer_read(&mut peer2).await;
            peer_send(
                &mut peer2,
                RECEIVER,
                ns::RECEIVER,
                r#"{"type":"RECEIVER_STATUS","requestId":1,"status":{"applications":[{"appId":"CC1AD845","sessionId":"other","transportId":"web-3"}]}}"#,
            )
            .await;
            // stream closes with no STOP message sent
            assert_eq!(peer_read(&mut peer2).await, None);
        });
        let err = open_stream(
            client2,
            Some("sess-7".into()),
            HEARTBEAT,
            WRITE_TIMEOUT,
            LAUNCH_WAIT,
        )
        .await
        .err();
        assert_eq!(err, Some(not_launched_error()));
        server2.await.expect("server2 ok");
    }

    #[tokio::test]
    async fn handles_ping_wanted_play_item_ids_and_refusals() {
        let (client, mut peer) = tokio::io::duplex(64 * 1024);
        let launch_peer = tokio::spawn(async move {
            let _ = peer_read(&mut peer).await;
            let _ = peer_read(&mut peer).await;
            peer_send(
                &mut peer,
                RECEIVER,
                ns::RECEIVER,
                r#"{"type":"RECEIVER_STATUS","requestId":1,"status":{"applications":[{"appId":"CC1AD845","sessionId":"s1","transportId":"web-1"}]}}"#,
            )
            .await;
            let _ = peer_read(&mut peer).await;
            peer
        });
        let (session, mut updates) =
            open_stream(client, None, HEARTBEAT, WRITE_TIMEOUT, LAUNCH_WAIT)
                .await
                .expect("open ok");
        let mut peer = launch_peer.await.expect("peer ready");

        // PING from receiver gets PONG back to same source
        peer_send(&mut peer, RECEIVER, ns::HEARTBEAT, r#"{"type":"PING"}"#).await;
        let pong = peer_read(&mut peer).await.expect("pong");
        assert_eq!(pong.namespace, ns::HEARTBEAT);
        assert_eq!(pong.destination, RECEIVER);
        assert_eq!(pong.object().unwrap()["type"], "PONG");

        // append, remove, and jump all return false before mediaSessionId is known
        assert!(!session.append(vec![sample_item()]));
        assert!(!session.remove(vec![11]));
        assert!(!session.jump(22, 5.0));

        // load + queued set_playing(false) followed by set_volume barrier guarantees wanted is buffered before MEDIA_STATUS
        session.load(vec![sample_item()], 10.0, true);
        session.set_playing(false);
        session.set_volume(CastVolume {
            level: 0.7,
            muted: false,
        });
        let load = peer_read(&mut peer).await.expect("queue load");
        let load_req = load.object().unwrap()["requestId"].as_i64().unwrap();
        assert_eq!(load.object().unwrap()["type"], "QUEUE_LOAD");

        let vol = peer_read(&mut peer).await.expect("set volume");
        assert_eq!(vol.namespace, ns::RECEIVER);
        assert_eq!(vol.object().unwrap()["type"], "SET_VOLUME");

        peer_send(
            &mut peer,
            "web-1",
            ns::MEDIA,
            r#"{"type":"MEDIA_STATUS","status":[{"mediaSessionId":42,"playerState":"PLAYING","currentTime":10.0}]}"#,
        )
        .await;
        let pause = peer_read(&mut peer).await.expect("deferred pause");
        assert_eq!(pause.object().unwrap()["type"], "PAUSE");
        assert_eq!(pause.object().unwrap()["mediaSessionId"], 42);

        // append, remove, and seek all carry mediaSessionId once known
        assert!(session.append(vec![sample_item()]));
        assert!(session.remove(vec![11]));
        session.seek(25.5);
        let ins = peer_read(&mut peer).await.expect("queue insert");
        assert_eq!(ins.object().unwrap()["type"], "QUEUE_INSERT");
        assert_eq!(ins.object().unwrap()["mediaSessionId"], 42);
        let rem = peer_read(&mut peer).await.expect("queue remove");
        assert_eq!(rem.object().unwrap()["type"], "QUEUE_REMOVE");
        assert_eq!(rem.object().unwrap()["itemIds"], json!([11]));
        let seek = peer_read(&mut peer).await.expect("seek");
        assert_eq!(seek.object().unwrap()["type"], "SEEK");
        assert_eq!(seek.object().unwrap()["currentTime"], 25.5);

        let status_update = updates.recv().await.expect("media status");
        assert_eq!(
            status_update,
            CastUpdate::Media(CastMediaStatus {
                session: 42,
                state: CastMediaState::Playing,
                idle_reason: None,
                position: 10.0,
                content_id: None,
            })
        );

        // item_ids resolves on QUEUE_ITEM_IDS reply
        let session_clone = session.clone();
        let ids_task = tokio::spawn(async move { session_clone.item_ids().await });
        let ask = peer_read(&mut peer).await.expect("get item ids");
        let ask_req = ask.object().unwrap()["requestId"].as_i64().unwrap();
        assert_eq!(ask.object().unwrap()["type"], "QUEUE_GET_ITEM_IDS");
        peer_send(
            &mut peer,
            "web-1",
            ns::MEDIA,
            &format!(r#"{{"type":"QUEUE_ITEM_IDS","requestId":{ask_req},"itemIds":[11,22,33]}}"#),
        )
        .await;
        assert_eq!(ids_task.await.unwrap(), Some(vec![11, 22, 33]));

        // refusal of QUEUE_GET_ITEM_IDS resolves item_ids to None without emitting Failed
        let session_clone2 = session.clone();
        let refused_ids_task = tokio::spawn(async move { session_clone2.item_ids().await });
        let ask2 = peer_read(&mut peer).await.expect("second get item ids");
        let ask2_req = ask2.object().unwrap()["requestId"].as_i64().unwrap();
        peer_send(
            &mut peer,
            "web-1",
            ns::MEDIA,
            &format!(r#"{{"type":"INVALID_REQUEST","requestId":{ask2_req}}}"#),
        )
        .await;
        assert_eq!(refused_ids_task.await.unwrap(), None);

        // refusal of load emits Failed { jump: false }, then jump refusal emits Failed { jump: true }
        peer_send(
            &mut peer,
            "web-1",
            ns::MEDIA,
            &format!(r#"{{"type":"LOAD_FAILED","requestId":{load_req}}}"#),
        )
        .await;
        assert_eq!(
            updates.recv().await,
            Some(CastUpdate::Failed { jump: false })
        );

        assert!(session.jump(22, 5.0));
        let jump = peer_read(&mut peer).await.expect("jump");
        let jump_req = jump.object().unwrap()["requestId"].as_i64().unwrap();
        assert_eq!(jump.object().unwrap()["type"], "QUEUE_UPDATE");
        peer_send(
            &mut peer,
            "web-1",
            ns::MEDIA,
            &format!(r#"{{"type":"INVALID_REQUEST","requestId":{jump_req}}}"#),
        )
        .await;
        assert_eq!(
            updates.recv().await,
            Some(CastUpdate::Failed { jump: true })
        );

        // idle/finished media status parses cleanly before closing via transport CLOSE
        peer_send(
            &mut peer,
            "web-1",
            ns::MEDIA,
            r#"{"type":"MEDIA_STATUS","status":[{"mediaSessionId":42,"playerState":"IDLE","idleReason":"FINISHED","currentTime":180}]}"#,
        )
        .await;
        assert_eq!(
            updates.recv().await,
            Some(CastUpdate::Media(CastMediaStatus {
                session: 42,
                state: CastMediaState::Idle,
                idle_reason: Some(CastIdleReason::Finished),
                position: 180.0,
                content_id: None,
            }))
        );
        peer_send(&mut peer, "web-1", ns::CONNECTION, r#"{"type":"CLOSE"}"#).await;
        assert_eq!(updates.recv().await, None);
        assert!(!session.append(vec![sample_item()]));
        assert!(!session.remove(vec![11]));
        assert!(!session.jump(22, 5.0));
    }

    #[tokio::test]
    async fn launch_error_fails_open_immediately() {
        let (client, mut peer) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move {
            let _ = peer_read(&mut peer).await;
            let _ = peer_read(&mut peer).await;
            peer_send(
                &mut peer,
                RECEIVER,
                ns::RECEIVER,
                r#"{"type":"LAUNCH_ERROR"}"#,
            )
            .await;
        });
        let err = open_stream(client, None, HEARTBEAT, WRITE_TIMEOUT, LAUNCH_WAIT)
            .await
            .err();
        assert_eq!(err, Some(not_launched_error()));
        server.await.expect("server ok");
    }

    #[tokio::test]
    async fn heartbeat_closes_after_three_missed_beats() {
        let (client, mut peer) = tokio::io::duplex(64 * 1024);
        let beat = Duration::from_millis(50);
        let server = tokio::spawn(async move {
            let _ = peer_read(&mut peer).await;
            let _ = peer_read(&mut peer).await;
            peer_send(
                &mut peer,
                RECEIVER,
                ns::RECEIVER,
                r#"{"type":"RECEIVER_STATUS","requestId":1,"status":{"applications":[{"appId":"CC1AD845","sessionId":"s-hb","transportId":"web-hb"}]}}"#,
            )
            .await;
            let _ = peer_read(&mut peer).await;
            // expect 3 unanswered PINGs followed by transport CLOSE
            for _ in 0..MISSED_BEATS {
                let ping = peer_read(&mut peer).await.expect("ping");
                assert_eq!(ping.namespace, ns::HEARTBEAT);
                assert_eq!(ping.object().unwrap()["type"], "PING");
            }
            let close = peer_read(&mut peer)
                .await
                .expect("close after missed beats");
            assert_eq!(close.namespace, ns::CONNECTION);
            assert_eq!(close.object().unwrap()["type"], "CLOSE");
        });

        let (_session, mut updates) = open_stream(client, None, beat, WRITE_TIMEOUT, LAUNCH_WAIT)
            .await
            .expect("open ok");
        assert_eq!(updates.recv().await, None);
        server.await.expect("server ok");
    }

    #[tokio::test]
    async fn receiver_takeover_closes_without_stopping_new_app() {
        let (client, mut peer) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move {
            let _ = peer_read(&mut peer).await;
            let _ = peer_read(&mut peer).await;
            peer_send(
                &mut peer,
                RECEIVER,
                ns::RECEIVER,
                r#"{"type":"RECEIVER_STATUS","requestId":1,"status":{"applications":[{"appId":"CC1AD845","sessionId":"mine","transportId":"web-m"}]}}"#,
            )
            .await;
            let _ = peer_read(&mut peer).await;
            // another sender takes over the device with a different sessionId
            peer_send(
                &mut peer,
                RECEIVER,
                ns::RECEIVER,
                r#"{"type":"RECEIVER_STATUS","status":{"applications":[{"appId":"OTHER","sessionId":"theirs","transportId":"web-t"}]}}"#,
            )
            .await;
            let close = peer_read(&mut peer).await.expect("close without stop");
            assert_eq!(close.namespace, ns::CONNECTION);
            assert_eq!(close.destination, "web-m");
            assert_eq!(close.object().unwrap()["type"], "CLOSE");
        });

        let (_session, mut updates) =
            open_stream(client, None, HEARTBEAT, WRITE_TIMEOUT, LAUNCH_WAIT)
                .await
                .expect("open ok");
        assert_eq!(updates.recv().await, None);
        server.await.expect("server ok");
    }

    #[tokio::test]
    async fn stalled_writer_times_out_and_breaks_session() {
        let (client, mut peer) = tokio::io::duplex(256);
        let write_timeout = Duration::from_millis(60);
        let server = tokio::spawn(async move {
            let _ = peer_read(&mut peer).await;
            let _ = peer_read(&mut peer).await;
            peer_send(
                &mut peer,
                RECEIVER,
                ns::RECEIVER,
                r#"{"type":"RECEIVER_STATUS","requestId":1,"status":{"applications":[{"appId":"CC1AD845","sessionId":"s-stall","transportId":"web-s"}]}}"#,
            )
            .await;
            let _ = peer_read(&mut peer).await;
            // keep peer alive without draining reads so the duplex buffer fills up
            peer
        });

        let (session, mut updates) =
            open_stream(client, None, HEARTBEAT, write_timeout, LAUNCH_WAIT)
                .await
                .expect("open ok");
        let _peer = server.await.expect("server ok");
        // push enough payload to fill the 256-byte duplex buffer so send() hits write_timeout
        session.load(vec![sample_item(), sample_item()], 0.0, true);
        let closed = tokio::time::timeout(Duration::from_secs(1), updates.recv())
            .await
            .expect("actor should time out write rather than hang");
        assert_eq!(closed, None);
    }

    #[tokio::test]
    async fn load_and_empty_status_clear_media_session_and_close_drop_sends_stop() {
        let (client, mut peer) = tokio::io::duplex(64 * 1024);
        let launch_peer = tokio::spawn(async move {
            let _ = peer_read(&mut peer).await;
            let _ = peer_read(&mut peer).await;
            peer_send(
                &mut peer,
                RECEIVER,
                ns::RECEIVER,
                r#"{"type":"RECEIVER_STATUS","requestId":1,"status":{"applications":[{"appId":"CC1AD845","sessionId":"s-clr","transportId":"web-c"}]}}"#,
            )
            .await;
            let _ = peer_read(&mut peer).await;
            peer
        });
        let (session, mut updates) =
            open_stream(client, None, HEARTBEAT, WRITE_TIMEOUT, LAUNCH_WAIT)
                .await
                .expect("open ok");
        let mut peer = launch_peer.await.expect("peer ready");

        // MEDIA_STATUS enables media commands, then load() immediately disables them until the next status
        peer_send(
            &mut peer,
            "web-c",
            ns::MEDIA,
            r#"{"type":"MEDIA_STATUS","status":[{"mediaSessionId":9,"playerState":"PLAYING","currentTime":0}]}"#,
        )
        .await;
        assert!(matches!(updates.recv().await, Some(CastUpdate::Media(_))));
        assert!(session.append(vec![sample_item()]));
        let _ = peer_read(&mut peer).await.expect("append");

        session.load(vec![sample_item()], 0.0, true);
        assert!(!session.append(vec![sample_item()]));
        assert!(!session.remove(vec![1]));
        assert!(!session.jump(1, 0.0));
        let _ = peer_read(&mut peer).await.expect("load");

        // next MEDIA_STATUS re-enables commands; an empty status array clears mediaSessionId again
        peer_send(
            &mut peer,
            "web-c",
            ns::MEDIA,
            r#"{"type":"MEDIA_STATUS","status":[{"mediaSessionId":10,"playerState":"PLAYING","currentTime":0}]}"#,
        )
        .await;
        assert!(matches!(updates.recv().await, Some(CastUpdate::Media(_))));
        assert!(session.remove(vec![2]));
        let _ = peer_read(&mut peer).await.expect("remove");

        peer_send(
            &mut peer,
            "web-c",
            ns::MEDIA,
            r#"{"type":"MEDIA_STATUS","status":[]}"#,
        )
        .await;
        assert_eq!(updates.recv().await, Some(CastUpdate::Cleared));
        assert!(!session.append(vec![sample_item()]));

        // a second empty status while already cleared does not emit a duplicate Cleared
        peer_send(
            &mut peer,
            "web-c",
            ns::MEDIA,
            r#"{"type":"MEDIA_STATUS","status":[]}"#,
        )
        .await;
        peer_send(
            &mut peer,
            RECEIVER,
            ns::RECEIVER,
            r#"{"type":"RECEIVER_STATUS","requestId":1,"status":{"applications":[{"appId":"CC1AD845","sessionId":"s-clr","transportId":"web-c"}],"volume":{"level":0.4,"muted":false}}}"#,
        )
        .await;
        assert_eq!(
            updates.recv().await,
            Some(CastUpdate::Volume(CastVolume {
                level: 0.4,
                muted: false,
            }))
        );

        // closing and immediately dropping the last handle still delivers STOP and CLOSE
        session.close(true);
        drop(session);
        let stop = peer_read(&mut peer).await.expect("stop");
        assert_eq!(stop.object().unwrap()["type"], "STOP");
        assert_eq!(stop.object().unwrap()["sessionId"], "s-clr");
        let close = peer_read(&mut peer).await.expect("close");
        assert_eq!(close.object().unwrap()["type"], "CLOSE");
        assert_eq!(updates.recv().await, None);
    }

    #[tokio::test]
    async fn rejoin_empty_status_emits_cleared_while_fresh_empty_status_stays_quiet() {
        // rejoin GET_STATUS returning an empty media array emits CastUpdate::Cleared
        let (client, mut peer) = tokio::io::duplex(64 * 1024);
        let launch_peer = tokio::spawn(async move {
            let _ = peer_read(&mut peer).await;
            let _ = peer_read(&mut peer).await;
            peer_send(
                &mut peer,
                RECEIVER,
                ns::RECEIVER,
                r#"{"type":"RECEIVER_STATUS","requestId":1,"status":{"applications":[{"appId":"CC1AD845","sessionId":"sess-r","transportId":"web-r"}]}}"#,
            )
            .await;
            let _ = peer_read(&mut peer).await;
            let get_media = peer_read(&mut peer).await.expect("media get status");
            assert_eq!(get_media.object().unwrap()["type"], "GET_STATUS");
            peer
        });
        let (session, mut updates) = open_stream(
            client,
            Some("sess-r".into()),
            HEARTBEAT,
            WRITE_TIMEOUT,
            LAUNCH_WAIT,
        )
        .await
        .expect("rejoin ok");
        let mut peer = launch_peer.await.expect("peer ready");
        peer_send(
            &mut peer,
            "web-r",
            ns::MEDIA,
            r#"{"type":"MEDIA_STATUS","status":[]}"#,
        )
        .await;
        assert_eq!(updates.recv().await, Some(CastUpdate::Cleared));
        assert!(!session.append(vec![sample_item()]));
        session.close(false);

        // fresh launch receiving an unsolicited empty media array must not emit Cleared
        let (client2, mut peer2) = tokio::io::duplex(64 * 1024);
        let launch_peer2 = tokio::spawn(async move {
            let _ = peer_read(&mut peer2).await;
            let _ = peer_read(&mut peer2).await;
            peer_send(
                &mut peer2,
                RECEIVER,
                ns::RECEIVER,
                r#"{"type":"RECEIVER_STATUS","requestId":1,"status":{"applications":[{"appId":"CC1AD845","sessionId":"sess-f","transportId":"web-f"}]}}"#,
            )
            .await;
            let _ = peer_read(&mut peer2).await;
            peer2
        });
        let (session2, mut updates2) =
            open_stream(client2, None, HEARTBEAT, WRITE_TIMEOUT, LAUNCH_WAIT)
                .await
                .expect("fresh launch ok");
        let mut peer2 = launch_peer2.await.expect("peer2 ready");
        peer_send(
            &mut peer2,
            "web-f",
            ns::MEDIA,
            r#"{"type":"MEDIA_STATUS","status":[]}"#,
        )
        .await;
        peer_send(
            &mut peer2,
            RECEIVER,
            ns::RECEIVER,
            r#"{"type":"RECEIVER_STATUS","requestId":1,"status":{"applications":[{"appId":"CC1AD845","sessionId":"sess-f","transportId":"web-f"}],"volume":{"level":0.25,"muted":true}}}"#,
        )
        .await;
        assert_eq!(
            updates2.recv().await,
            Some(CastUpdate::Volume(CastVolume {
                level: 0.25,
                muted: true,
            }))
        );
        session2.close(true);
    }

    #[test]
    fn media_gate_epoch_ignores_stale_status_until_load_applies() {
        let media_gate = Arc::new(Mutex::new(MediaGate {
            load_epoch: 0,
            has_session: true,
        }));
        let (cmd_tx, mut cmd_rx) = mpsc::channel(CMD_BUFFER);
        let (close_tx, _close_rx) = watch::channel(None);
        let session = CastSession {
            id: 1,
            app_session: Arc::new(OnceLock::new()),
            media_gate: Arc::clone(&media_gate),
            cmd_tx,
            close_tx,
        };
        let mut actor = Actor::new(
            tokio::io::sink(),
            WRITE_TIMEOUT,
            None,
            Arc::new(OnceLock::new()),
            media_gate,
            None,
        );
        actor.transport = Some("web-1".into());
        actor.media_session = Some(10);

        // queuing load bumps load_epoch so a late MEDIA_STATUS from the old track cannot re-open the gate
        session.load(vec![sample_item()], 0.0, true);
        assert!(!session.append(vec![sample_item()]));
        actor.set_media_session(Some(10));
        assert!(!session.append(vec![sample_item()]));

        // once Actor applies the matching load epoch, the next MEDIA_STATUS opens the gate again
        let epoch = match cmd_rx.try_recv().expect("queued load") {
            Command::Load { epoch, .. } => epoch,
            _ => panic!("expected load command"),
        };
        actor.applied_epoch = epoch;
        actor.set_media_session(None);
        assert!(!session.append(vec![sample_item()]));
        actor.set_media_session(Some(11));
        assert!(session.append(vec![sample_item()]));
        assert!(session.remove(vec![1]));
        assert!(session.jump(1, 0.0));
    }

    #[test]
    fn bounded_channel_full_rejects_media_commands_and_close_still_signals() {
        let (cmd_tx, mut cmd_rx) = mpsc::channel(CMD_BUFFER);
        let (close_tx, close_rx) = watch::channel(None);
        let session = CastSession {
            id: 1,
            app_session: Arc::new(OnceLock::new()),
            media_gate: Arc::new(Mutex::new(MediaGate {
                load_epoch: 0,
                has_session: true,
            })),
            cmd_tx,
            close_tx,
        };

        for _ in 0..CMD_BUFFER {
            assert!(session.append(vec![sample_item()]));
        }
        assert!(!session.append(vec![sample_item()]));
        assert!(!session.remove(vec![1]));
        assert!(!session.jump(1, 0.0));

        // freeing one slot lets the next media command through
        assert!(cmd_rx.try_recv().is_ok());
        assert!(session.jump(7, 3.5));

        // close still signals even when the command buffer is completely full
        session.close(true);
        assert_eq!(*close_rx.borrow(), Some(true));
        assert!(!session.append(vec![sample_item()]));
        assert!(!session.remove(vec![1]));
        assert!(!session.jump(1, 0.0));
    }

    #[tokio::test]
    async fn late_status_for_the_replaced_media_is_ignored_after_load() {
        let (client, mut peer) = tokio::io::duplex(64 * 1024);
        let launch_peer = tokio::spawn(async move {
            let _ = peer_read(&mut peer).await;
            let _ = peer_read(&mut peer).await;
            peer_send(
                &mut peer,
                RECEIVER,
                ns::RECEIVER,
                r#"{"type":"RECEIVER_STATUS","requestId":1,"status":{"applications":[{"appId":"CC1AD845","sessionId":"s","transportId":"web-1"}]}}"#,
            )
            .await;
            let _ = peer_read(&mut peer).await;
            peer
        });
        let (session, mut updates) =
            open_stream(client, None, HEARTBEAT, WRITE_TIMEOUT, LAUNCH_WAIT)
                .await
                .expect("open ok");
        let mut peer = launch_peer.await.expect("peer ready");
        peer_send(
            &mut peer,
            "web-1",
            ns::MEDIA,
            r#"{"type":"MEDIA_STATUS","status":[{"mediaSessionId":9,"playerState":"PLAYING","currentTime":0}]}"#,
        )
        .await;
        assert!(matches!(updates.recv().await, Some(CastUpdate::Media(_))));

        session.load(vec![sample_item()], 0.0, false);
        let load = peer_read(&mut peer).await.expect("load");
        let load_req = load.object().unwrap()["requestId"].as_i64().unwrap();
        peer_send(
            &mut peer,
            "web-1",
            ns::MEDIA,
            r#"{"type":"MEDIA_STATUS","requestId":0,"status":[{"mediaSessionId":9,"playerState":"IDLE","idleReason":"INTERRUPTED"}]}"#,
        )
        .await;
        // a volume update proves the stale status was handled before checking the gate
        peer_send(
            &mut peer,
            RECEIVER,
            ns::RECEIVER,
            r#"{"type":"RECEIVER_STATUS","status":{"applications":[{"appId":"CC1AD845","sessionId":"s","transportId":"web-1"}],"volume":{"level":0.3,"muted":false}}}"#,
        )
        .await;
        assert!(matches!(updates.recv().await, Some(CastUpdate::Volume(_))));
        assert!(!session.append(vec![sample_item()]));

        // the reply to the load counts even when the receiver keeps the same media session
        peer_send(
            &mut peer,
            "web-1",
            ns::MEDIA,
            &format!(
                r#"{{"type":"MEDIA_STATUS","requestId":{load_req},"status":[{{"mediaSessionId":9,"playerState":"PAUSED","currentTime":0}}]}}"#
            ),
        )
        .await;
        assert!(matches!(
            updates.recv().await,
            Some(CastUpdate::Media(CastMediaStatus {
                state: CastMediaState::Paused,
                ..
            }))
        ));
        assert!(session.append(vec![sample_item()]));
        session.close(false);
    }

    #[tokio::test]
    async fn buffers_seek_until_media_session_and_adopts_reused_playing_session() {
        let (client, mut peer) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move {
            let _ = peer_read(&mut peer).await.expect("connect");
            let _ = peer_read(&mut peer).await.expect("launch");
            peer_send(
                &mut peer,
                RECEIVER,
                ns::RECEIVER,
                r#"{"type":"RECEIVER_STATUS","requestId":1,"status":{"applications":[{"appId":"CC1AD845","sessionId":"s","transportId":"web-1"}]}}"#,
            )
            .await;
            let _ = peer_read(&mut peer).await.expect("transport connect");
            peer
        });
        let (session, mut updates) =
            open_stream(client, None, HEARTBEAT, WRITE_TIMEOUT, LAUNCH_WAIT)
                .await
                .expect("open");
        let mut peer = server.await.expect("server");

        session.load(vec![sample_item()], 0.0, true);
        let _ = peer_read(&mut peer).await.expect("load");
        // Seek issued before MEDIA_STATUS must be buffered and flushed once session arrives.
        session.seek(42.5);
        peer_send(
            &mut peer,
            "web-1",
            ns::MEDIA,
            r#"{"type":"MEDIA_STATUS","requestId":0,"status":[{"mediaSessionId":11,"playerState":"PLAYING","currentTime":1.0}]}"#,
        )
        .await;
        let seek_msg = peer_read(&mut peer).await.expect("flushed seek");
        assert_eq!(seek_msg.object().unwrap()["type"], "SEEK");
        assert_eq!(seek_msg.object().unwrap()["mediaSessionId"], 11);
        assert_eq!(seek_msg.object().unwrap()["currentTime"], 42.5);
        assert!(matches!(updates.recv().await, Some(CastUpdate::Media(_))));

        // Reusing a replaced session ID is adopted when the receiver reports PLAYING.
        let status = CastMediaStatus {
            session: 11,
            state: CastMediaState::Playing,
            idle_reason: None,
            position: 0.0,
            content_id: None,
        };
        assert!(adopts_session(&status, Some(11), false, None));
        // While a load is pending, only a status naming the loaded item is adopted.
        let item = sample_item();
        assert!(!adopts_session(&status, Some(11), false, Some(&item)));
        let loaded = CastMediaStatus {
            content_id: Some("https://rr1---sn-x.googlevideo.com/videoplayback?id=1".into()),
            ..status.clone()
        };
        assert!(adopts_session(&loaded, Some(11), false, Some(&item)));
        let idle = CastMediaStatus {
            state: CastMediaState::Idle,
            ..status
        };
        assert!(!adopts_session(&idle, Some(11), false, None));
        assert!(adopts_session(&idle, Some(11), true, Some(&item)));

        session.close(false);
    }

    #[test]
    fn stalled_updates_drop_statuses_before_cleared_or_failed() {
        let (updates_tx, _updates_rx) = mpsc::channel(1);
        let mut actor = Actor::new(
            tokio::io::sink(),
            WRITE_TIMEOUT,
            None,
            Arc::new(OnceLock::new()),
            Arc::new(Mutex::new(MediaGate::default())),
            None,
        );
        let volume = CastUpdate::Volume(CastVolume {
            level: 0.5,
            muted: false,
        });
        actor.emit(&updates_tx, volume.clone());
        actor.emit(&updates_tx, CastUpdate::Cleared);
        for _ in 0..UPDATE_BUFFER {
            actor.emit(&updates_tx, volume.clone());
        }
        actor.emit(&updates_tx, CastUpdate::Failed { jump: false });
        assert_eq!(actor.pending.len(), UPDATE_BUFFER);
        assert_eq!(actor.pending.front(), Some(&CastUpdate::Cleared));
        assert_eq!(
            actor.pending.back(),
            Some(&CastUpdate::Failed { jump: false })
        );
    }

    // hands out one byte per read and stalls before each, so every read can be cancelled
    struct Trickle {
        data: Vec<u8>,
        at: usize,
        stall: bool,
    }

    impl AsyncRead for Trickle {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            self.stall = !self.stall;
            if self.stall {
                cx.waker().wake_by_ref();
                return std::task::Poll::Pending;
            }
            if let Some(&byte) = self.data.get(self.at) {
                buf.put_slice(&[byte]);
                self.at += 1;
            }
            std::task::Poll::Ready(Ok(()))
        }
    }

    fn trickle(data: Vec<u8>) -> FrameReader<Trickle> {
        FrameReader::new(Trickle {
            data,
            at: 0,
            stall: false,
        })
    }

    #[tokio::test]
    async fn frame_reader_survives_cancelled_byte_by_byte_reads() {
        let frame = CastMessage::new("web-1", ns::MEDIA, r#"{"type":"PING"}"#)
            .framed()
            .expect("small frame");
        let mut reader = trickle(frame.clone());
        let msg = loop {
            // a zero timeout drops the read after every byte, as select! does
            if let Ok(msg) = tokio::time::timeout(Duration::ZERO, reader.next_message()).await {
                break msg;
            }
        };
        assert_eq!(msg, CastMessage::decode(&frame[4..]));
        assert_eq!(reader.next_message().await, None);
    }

    #[tokio::test]
    async fn frame_reader_refuses_oversize_and_empty_headers() {
        assert_eq!(trickle(vec![0, 1, 0, 1, 0]).next_message().await, None);
        assert_eq!(trickle(vec![0, 0, 0, 0, 0]).next_message().await, None);
    }
}
