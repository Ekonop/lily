//! SABR audio streaming over UMP framing, used when YouTube withholds direct
//! audio URLs on the PO-token path.

use std::{
    collections::{BTreeMap, HashSet},
    fmt, io,
    ops::Bound,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use reqwest::header::{ACCEPT, ACCEPT_ENCODING, CONTENT_TYPE, USER_AGENT};
use tokio::sync::Notify;
use url::Url;

use super::head::{HopError, follow_googlevideo};
use crate::api::REMIX;
use crate::proto::{
    Value as PbValue, bytes_field_len, decode_base64url, iter_fields, iter_packed_varints,
    push_bytes_field, push_varint, push_varint_field, varint_field_len,
};

/// No part of a song comes near this, so a larger one means a broken answer.
pub const MAX_PART: usize = 2 << 20;
/// Cap on boundary-segment remainder bytes carried into the next range call.
const MAX_BUFFERED: usize = 512 << 10;
/// How long a parked live HTTP/2 SABR stream may stay idle between ranges.
pub(crate) const ACTIVE_TTL: Duration = Duration::from_secs(12);
const MAX_SEGMENTS: usize = 4096;
const LEAD_MS: i64 = 2000;
const MAX_STALLS: u32 = 3;
const MAX_RESTARTS: u32 = 6;
const MAX_BACKOFF_MS: u64 = 10_000;
const MAX_FIELD_VALUE: i64 = 1 << 40;
/// WEB_REMIX client number in SABR's `ClientInfo`.
const CLIENT_NAME: i64 = 67;
/// Audio alone, no video or captions.
const AUDIO_ONLY: i64 = 1;

mod part {
    pub const MEDIA_HEADER: usize = 20;
    pub const MEDIA: usize = 21;
    pub const MEDIA_END: usize = 22;
    pub const NEXT_REQUEST_POLICY: usize = 35;
    pub const REDIRECT: usize = 43;
    pub const ERROR: usize = 44;
    pub const RELOAD_PLAYER: usize = 46;
    pub const CONTEXT_UPDATE: usize = 57;
    pub const PROTECTION_STATUS: usize = 58;
    pub const CONTEXT_POLICY: usize = 59;
}

/// What every SABR request for one format repeats.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SabrDetails {
    pub video_id: String,
    pub last_modified: u64,
    pub xtags: Option<String>,
    /// Decoded `videoPlaybackUstreamerConfig` bytes.
    pub config: Vec<u8>,
    pub duration_ms: i64,
}

/// Shared cancellation signal bridging `Download::cancel()` into async SABR hooks.
#[derive(Debug, Default)]
pub struct Cancel {
    flag: AtomicBool,
    notify: Notify,
}

impl Cancel {
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    pub async fn cancelled(&self) {
        // Register the waiter before re-checking the flag so no cancel is missed.
        let notified = self.notify.notified();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

#[derive(Debug)]
pub enum SabrError {
    Malformed,
    Status(u16),
    Server,
    Stalled,
    Refused,
    Cancelled,
    Io(io::Error),
}

impl fmt::Display for SabrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed => f.write_str("malformed SABR answer"),
            Self::Status(code) => write!(f, "SABR answered {code}"),
            Self::Server => f.write_str("SABR reported a server error"),
            Self::Stalled => f.write_str("SABR stopped sending media"),
            Self::Refused => f.write_str("SABR refused the PO token"),
            Self::Cancelled => f.write_str("SABR download cancelled"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for SabrError {}

impl SabrError {
    pub fn is_connection(&self) -> bool {
        matches!(self, Self::Io(_))
    }

    pub fn is_refused(&self) -> bool {
        matches!(self, Self::Refused | Self::Status(403))
    }
}

/// UMP's own varint: leading 1-bits of the first byte name its length, value
/// little-endian (not protobuf's varint).
pub fn ump_varint(bytes: &[u8], at: &mut usize) -> Option<usize> {
    let first = *bytes.get(*at)? as usize;
    let len = if first < 0x80 {
        1
    } else if first < 0xC0 {
        2
    } else if first < 0xE0 {
        3
    } else if first < 0xF0 {
        4
    } else {
        5
    };
    if bytes.len() - *at < len {
        return None;
    }
    let b = |off: usize| bytes[*at + off] as usize;
    let value = match len {
        1 => first,
        2 => (first & 0x3F) | (b(1) << 6),
        3 => (first & 0x1F) | (b(1) << 5) | (b(2) << 13),
        4 => (first & 0x0F) | (b(1) << 4) | (b(2) << 12) | (b(3) << 20),
        _ => b(1) | (b(2) << 8) | (b(3) << 16) | (b(4) << 24),
    };
    *at += len;
    Some(value)
}

/// Zero-copy streaming UMP parser that yields `part::MEDIA` chunks directly as
/// slice offsets into the caller's read buffer instead of buffering whole parts.
struct StreamingUmp {
    state: UmpState,
    part_buf: Vec<u8>,
}

enum UmpState {
    Header {
        buf: [u8; 10],
        len: usize,
    },
    MediaId {
        remaining: usize,
        buf: [u8; 5],
        len: usize,
    },
    MediaData {
        id: usize,
        remaining: usize,
    },
    Control {
        kind: usize,
        remaining: usize,
    },
    Skip {
        remaining: usize,
    },
}

enum UmpStep {
    /// Complete control part payload is held in `StreamingUmp::part_buf()`.
    Control(usize),
    /// Media payload bytes live at `input[start..end]`.
    Media { id: usize, start: usize, end: usize },
}

fn is_control_part(kind: usize) -> bool {
    matches!(
        kind,
        part::MEDIA_HEADER
            | part::MEDIA_END
            | part::NEXT_REQUEST_POLICY
            | part::REDIRECT
            | part::ERROR
            | part::RELOAD_PLAYER
            | part::CONTEXT_UPDATE
            | part::CONTEXT_POLICY
            | part::PROTECTION_STATUS
    )
}

impl Default for StreamingUmp {
    fn default() -> Self {
        Self {
            state: UmpState::Header {
                buf: [0; 10],
                len: 0,
            },
            part_buf: Vec::new(),
        }
    }
}

impl StreamingUmp {
    fn header_state() -> UmpState {
        UmpState::Header {
            buf: [0; 10],
            len: 0,
        }
    }

    fn is_at_part_boundary(&self) -> bool {
        matches!(self.state, UmpState::Header { len: 0, .. })
    }

    fn part_buf(&self) -> &[u8] {
        &self.part_buf
    }

    fn next_step(&mut self, input: &[u8], pos: &mut usize) -> Result<Option<UmpStep>, SabrError> {
        loop {
            match &mut self.state {
                UmpState::Header { buf, len } => {
                    if *pos >= input.len() {
                        return Ok(None);
                    }
                    buf[*len] = input[*pos];
                    *len += 1;
                    *pos += 1;
                    let mut idx = 0;
                    let Some(part_type) = ump_varint(&buf[..*len], &mut idx) else {
                        continue;
                    };
                    let Some(size) = ump_varint(&buf[..*len], &mut idx) else {
                        continue;
                    };
                    if size > MAX_PART {
                        return Err(SabrError::Malformed);
                    }
                    if part_type == part::MEDIA {
                        if size == 0 {
                            self.state = Self::header_state();
                        } else {
                            self.state = UmpState::MediaId {
                                remaining: size,
                                buf: [0; 5],
                                len: 0,
                            };
                        }
                    } else if is_control_part(part_type) {
                        self.part_buf.clear();
                        if self.part_buf.capacity() > 16 * 1024 {
                            self.part_buf.shrink_to(4096);
                        }
                        if size == 0 {
                            self.state = Self::header_state();
                            return Ok(Some(UmpStep::Control(part_type)));
                        }
                        self.state = UmpState::Control {
                            kind: part_type,
                            remaining: size,
                        };
                    } else if size == 0 {
                        self.state = Self::header_state();
                    } else {
                        self.state = UmpState::Skip { remaining: size };
                    }
                }
                UmpState::MediaId {
                    remaining,
                    buf,
                    len,
                } => {
                    if *pos >= input.len() {
                        return Ok(None);
                    }
                    buf[*len] = input[*pos];
                    *len += 1;
                    *pos += 1;
                    *remaining -= 1;
                    let mut idx = 0;
                    if let Some(id) = ump_varint(&buf[..*len], &mut idx) {
                        let rem = *remaining;
                        if rem == 0 {
                            self.state = Self::header_state();
                            return Ok(Some(UmpStep::Media {
                                id,
                                start: *pos,
                                end: *pos,
                            }));
                        }
                        self.state = UmpState::MediaData { id, remaining: rem };
                    } else if *remaining == 0 {
                        self.state = Self::header_state();
                    }
                }
                UmpState::MediaData { id, remaining } => {
                    if *pos >= input.len() {
                        return Ok(None);
                    }
                    let start = *pos;
                    let take = (*remaining).min(input.len() - start);
                    let end = start + take;
                    *pos = end;
                    *remaining -= take;
                    let id = *id;
                    if *remaining == 0 {
                        self.state = Self::header_state();
                    }
                    return Ok(Some(UmpStep::Media { id, start, end }));
                }
                UmpState::Control { kind, remaining } => {
                    if *pos >= input.len() {
                        return Ok(None);
                    }
                    let take = (*remaining).min(input.len() - *pos);
                    self.part_buf.extend_from_slice(&input[*pos..*pos + take]);
                    *pos += take;
                    *remaining -= take;
                    if *remaining == 0 {
                        let kind = *kind;
                        self.state = Self::header_state();
                        return Ok(Some(UmpStep::Control(kind)));
                    }
                }
                UmpState::Skip { remaining } => {
                    if *pos >= input.len() {
                        return Ok(None);
                    }
                    let take = (*remaining).min(input.len() - *pos);
                    *pos += take;
                    *remaining -= take;
                    if *remaining == 0 {
                        self.state = Self::header_state();
                    }
                }
            }
        }
    }
}

/// Where a SABR segment lies in the file and in song time.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MediaHeader {
    id: usize,
    itag: u32,
    is_init: bool,
    sequence: Option<i64>,
    start: i64,
    length: i64,
    start_ms: i64,
    duration_ms: i64,
}

impl MediaHeader {
    fn parse(payload: &[u8]) -> Option<Self> {
        let (mut id, mut itag, mut length, mut is_init) = (None, None, None, None);
        let (mut sequence, mut start_raw, mut start_ms, mut duration_ms) = (None, None, None, None);
        for entry in iter_fields(payload) {
            let (field, val) = entry.ok()?;
            if let PbValue::Varint(v) = val {
                match field {
                    1 if id.is_none() => id = Some(v),
                    3 if itag.is_none() => itag = Some(v),
                    6 if start_raw.is_none() => start_raw = Some(v),
                    8 if is_init.is_none() => is_init = Some(v),
                    9 if sequence.is_none() => sequence = Some(v),
                    11 if start_ms.is_none() => start_ms = Some(v),
                    12 if duration_ms.is_none() => duration_ms = Some(v),
                    14 if length.is_none() => length = Some(v),
                    _ => {}
                }
            }
        }
        let id = usize::try_from(id?).ok()?;
        let itag = u32::try_from(itag?).ok()?;
        let length = i64::try_from(length?).ok()?;
        let is_init = is_init == Some(1);
        let sequence = sequence.map(i64::try_from).transpose().ok()?;
        let start = i64::try_from(start_raw.unwrap_or(0)).ok()?;
        let start_ms = i64::try_from(start_ms.unwrap_or(0)).ok()?;
        let duration_ms = i64::try_from(duration_ms.unwrap_or(0)).ok()?;
        let bounded = |v: i64| (0..=MAX_FIELD_VALUE).contains(&v);
        if ![start, length, start_ms, duration_ms, sequence.unwrap_or(0)]
            .into_iter()
            .all(bounded)
            || length <= 0
            || (!is_init && (sequence.is_none() || start_raw.is_none()))
        {
            return None;
        }
        Some(Self {
            id,
            itag,
            is_init,
            sequence,
            start,
            length,
            start_ms,
            duration_ms,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Run {
    first: i64,
    last: i64,
    start_ms: i64,
    end_ms: i64,
}

fn push_len_header(buf: &mut Vec<u8>, field: u64, len: usize) {
    push_varint(buf, (field << 3) | 2);
    push_varint(buf, len as u64);
}

fn encode_format_pb(itag: u32, details: &SabrDetails) -> Vec<u8> {
    let mut len = varint_field_len(1, u64::from(itag)) + varint_field_len(2, details.last_modified);
    if let Some(xtags) = &details.xtags {
        len += bytes_field_len(3, xtags.len());
    }
    let mut out = Vec::with_capacity(len);
    push_varint_field(&mut out, 1, u64::from(itag));
    push_varint_field(&mut out, 2, details.last_modified);
    if let Some(xtags) = &details.xtags {
        push_bytes_field(&mut out, 3, xtags.as_bytes());
    }
    debug_assert_eq!(out.len(), len);
    out
}

struct SabrRequest<'a> {
    player_ms: i64,
    initialised: bool,
    run: Option<&'a Run>,
    token: Option<&'a [u8]>,
    cookie: Option<&'a [u8]>,
    contexts: &'a SabrContexts,
}

impl SabrRequest<'_> {
    #[cfg(test)]
    fn encode(&self, itag: u32, details: &SabrDetails) -> Vec<u8> {
        let format_pb = encode_format_pb(itag, details);
        self.encode_with_format(&format_pb, &details.config)
    }

    fn encode_with_format(&self, format_pb: &[u8], config: &[u8]) -> Vec<u8> {
        let player_ms = self.player_ms.max(0) as u64;
        let state_len = varint_field_len(28, player_ms) + varint_field_len(40, AUDIO_ONLY as u64);

        let run_lengths = self.run.map(|run| {
            let start_ms = run.start_ms.max(0) as u64;
            let duration = run.end_ms.saturating_sub(run.start_ms).max(0) as u64;
            let first = run.first.max(0) as u64;
            let last = run.last.max(0) as u64;
            let time_range_len = varint_field_len(1, start_ms)
                + varint_field_len(2, duration)
                + varint_field_len(3, 1000);
            let buffered_len = bytes_field_len(1, format_pb.len())
                + varint_field_len(2, start_ms)
                + varint_field_len(3, duration)
                + varint_field_len(4, first)
                + varint_field_len(5, last)
                + bytes_field_len(6, time_range_len);
            (
                start_ms,
                duration,
                first,
                last,
                time_range_len,
                buffered_len,
            )
        });

        let version = REMIX.version().as_bytes();
        let client_info_len = bytes_field_len(1, 2)
            + varint_field_len(16, CLIENT_NAME as u64)
            + bytes_field_len(17, version.len());
        let mut ctx_len = bytes_field_len(1, client_info_len);
        if let Some(token) = self.token {
            ctx_len += bytes_field_len(2, token.len());
        }
        if let Some(cookie) = self.cookie {
            ctx_len += bytes_field_len(3, cookie.len());
        }
        for (&kind, value) in &self.contexts.held {
            if self.contexts.active.contains(&kind) {
                let item_len = varint_field_len(1, kind as u64) + bytes_field_len(2, value.len());
                ctx_len += bytes_field_len(5, item_len);
            } else {
                ctx_len += varint_field_len(6, kind as u64);
            }
        }

        let mut total = bytes_field_len(1, state_len)
            + bytes_field_len(5, config.len())
            + bytes_field_len(16, format_pb.len())
            + bytes_field_len(19, ctx_len);
        if self.initialised {
            total += bytes_field_len(2, format_pb.len());
        }
        if let Some((_, _, _, _, _, buffered_len)) = run_lengths {
            total += bytes_field_len(3, buffered_len);
        }

        let mut body = Vec::with_capacity(total);
        push_len_header(&mut body, 1, state_len);
        push_varint_field(&mut body, 28, player_ms);
        push_varint_field(&mut body, 40, AUDIO_ONLY as u64);

        if self.initialised {
            push_bytes_field(&mut body, 2, format_pb);
        }
        if let Some((start_ms, duration, first, last, time_range_len, buffered_len)) = run_lengths {
            push_len_header(&mut body, 3, buffered_len);
            push_bytes_field(&mut body, 1, format_pb);
            push_varint_field(&mut body, 2, start_ms);
            push_varint_field(&mut body, 3, duration);
            push_varint_field(&mut body, 4, first);
            push_varint_field(&mut body, 5, last);
            push_len_header(&mut body, 6, time_range_len);
            push_varint_field(&mut body, 1, start_ms);
            push_varint_field(&mut body, 2, duration);
            push_varint_field(&mut body, 3, 1000);
        }
        push_bytes_field(&mut body, 5, config);
        push_bytes_field(&mut body, 16, format_pb);

        push_len_header(&mut body, 19, ctx_len);
        push_len_header(&mut body, 1, client_info_len);
        push_bytes_field(&mut body, 1, b"en");
        push_varint_field(&mut body, 16, CLIENT_NAME as u64);
        push_bytes_field(&mut body, 17, version);
        if let Some(token) = self.token {
            push_bytes_field(&mut body, 2, token);
        }
        if let Some(cookie) = self.cookie {
            push_bytes_field(&mut body, 3, cookie);
        }
        for (&kind, value) in &self.contexts.held {
            if self.contexts.active.contains(&kind) {
                let item_len = varint_field_len(1, kind as u64) + bytes_field_len(2, value.len());
                push_len_header(&mut body, 5, item_len);
                push_varint_field(&mut body, 1, kind as u64);
                push_bytes_field(&mut body, 2, value);
            } else {
                push_varint_field(&mut body, 6, kind as u64);
            }
        }
        debug_assert_eq!(body.len(), total);
        body
    }
}

/// Context blobs googlevideo asks to have echoed back across SABR requests.
#[derive(Default)]
struct SabrContexts {
    held: BTreeMap<i64, Vec<u8>>,
    active: HashSet<i64>,
}

impl SabrContexts {
    #[cfg(test)]
    fn sent(&self) -> Vec<(i64, Vec<u8>)> {
        self.held
            .iter()
            .filter(|(k, _)| self.active.contains(k))
            .map(|(&k, v)| (k, v.clone()))
            .collect()
    }

    #[cfg(test)]
    fn unsent(&self) -> Vec<i64> {
        self.held
            .keys()
            .filter(|k| !self.active.contains(k))
            .copied()
            .collect()
    }

    fn update(&mut self, payload: &[u8]) {
        let (mut kind, mut value, mut send, mut write_policy) = (None, None, None, None);
        for entry in iter_fields(payload) {
            let Ok((field, val)) = entry else {
                return;
            };
            match (field, val) {
                (1, PbValue::Varint(v)) if kind.is_none() => kind = Some(v),
                (3, PbValue::Bytes(b)) if value.is_none() => value = Some(b),
                (4, PbValue::Varint(v)) if send.is_none() => send = Some(v),
                (5, PbValue::Varint(v)) if write_policy.is_none() => write_policy = Some(v),
                _ => {}
            }
        }
        let (Some(kind), Some(value)) = (kind, value) else {
            return;
        };
        let key = kind as i64;
        // Write policy 2 keeps an existing value.
        if write_policy != Some(2) || !self.held.contains_key(&key) {
            self.held.insert(key, value.to_vec());
        }
        if send == Some(1) {
            self.active.insert(key);
        }
    }

    fn apply_policy(&mut self, payload: &[u8]) {
        if iter_fields(payload).any(|entry| entry.is_err()) {
            return;
        }
        for entry in iter_fields(payload) {
            let Ok((number, value)) = entry else {
                return;
            };
            let mut apply = |v: u64| {
                let kind = v as i64;
                match number {
                    1 => {
                        self.active.insert(kind);
                    }
                    2 => {
                        self.active.remove(&kind);
                    }
                    3 => {
                        self.held.remove(&kind);
                        self.active.remove(&kind);
                    }
                    _ => {}
                }
            };
            match value {
                PbValue::Varint(v) => apply(v),
                PbValue::Bytes(packed) => {
                    for v in iter_packed_varints(packed) {
                        apply(v);
                    }
                }
                _ => {}
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Segment {
    length: i64,
    start_ms: i64,
}

/// Remainder of a boundary segment already received past a range's end.
struct Leftover {
    start: i64,
    data: Vec<u8>,
    cursor: usize,
}

impl Leftover {
    fn available(&self) -> usize {
        self.data.len() - self.cursor
    }

    fn end(&self) -> i64 {
        self.start + self.available() as i64
    }

    fn is_empty(&self) -> bool {
        self.cursor >= self.data.len()
    }

    fn take(&mut self, at: i64, end: i64) -> Option<Vec<u8>> {
        if at < self.start || at >= self.end() || at >= end {
            return None;
        }
        let offset = self.cursor + (at - self.start) as usize;
        let count = (end.min(self.end()) - at) as usize;
        let slice = if offset + count == self.data.len() {
            let mut moved = std::mem::take(&mut self.data);
            if offset > 0 {
                moved.drain(..offset);
            }
            self.cursor = 0;
            moved
        } else {
            self.cursor = offset + count;
            self.data[offset..offset + count].to_vec()
        };
        self.start = at + count as i64;
        Some(slice)
    }
}

/// Completed SABR run saved so the next consecutive range resumes without restarting.
#[derive(Clone)]
struct Continuation {
    run: Run,
    byte_end: i64,
}

/// Live HTTP/2 SABR response stream parked between consecutive paced ranges so
/// remaining in-flight segments are drained without opening a new POST.
struct ActiveStream {
    stream: Box<dyn io::Read + Send>,
    ump: StreamingUmp,
    segments: Vec<(usize, MediaHeader, i64)>,
    pending_header: Option<MediaHeader>,
    pending_buf: Vec<u8>,
    run: Option<Run>,
    run_byte_end: Option<i64>,
    next_byte: i64,
    parked_at: Instant,
}

struct SessionState {
    url: String,
    details: SabrDetails,
    /// Pre-encoded `FormatId` protobuf reused across every SABR request.
    format_pb: Vec<u8>,
    cookie: Option<Vec<u8>>,
    contexts: SabrContexts,
    requests: u64,
    segments: BTreeMap<i64, Segment>,
    init_length: Option<i64>,
    token: Option<Vec<u8>>,
    leftover: Option<Leftover>,
    continuation: Option<Continuation>,
    active: Option<ActiveStream>,
    /// Bumped per `fetch_range` so a superseded seek cannot clobber newer state.
    delivery_id: u64,
}

impl SessionState {
    fn record_segment(&mut self, start: i64, length: i64, start_ms: i64) {
        if self.segments.len() >= MAX_SEGMENTS && !self.segments.contains_key(&start) {
            // Drop the oldest byte offset first so a newly inserted seek target stays cached.
            self.segments.pop_first();
        }
        self.segments.insert(start, Segment { length, start_ms });
    }
}

#[derive(Default)]
struct Answer {
    progressed: bool,
    backoff_ms: u64,
    restart: Option<i64>,
    pending: bool,
    rejected: bool,
    reload: bool,
}

/// One blocking SABR transport call: returns status + readable response stream.
#[cfg(test)]
pub(crate) type Transport = Box<
    dyn Fn(&str, &str, Vec<u8>) -> Result<(u16, Box<dyn io::Read + Send>), SabrError> + Send + Sync,
>;

/// Internal cancel-aware SABR transport so live POSTs abort straight away on skip.
type CancelTransport = Box<
    dyn Fn(&str, &str, Vec<u8>, &Arc<Cancel>) -> Result<(u16, Box<dyn io::Read + Send>), SabrError>
        + Send
        + Sync,
>;

/// Reloads a lapsed SABR address for the same encode.
pub(crate) type Reload =
    Box<dyn Fn(&Arc<Cancel>) -> Result<(String, SabrDetails), SabrError> + Send + Sync>;

pub(crate) type TokenFn = Box<dyn Fn(&str, &Arc<Cancel>) -> Option<String> + Send + Sync>;
pub(crate) type DiscardFn = Box<dyn Fn() + Send + Sync>;

/// Fetches or discards PO tokens on demand for this SABR session.
pub(crate) struct TokenHooks {
    pub token: TokenFn,
    pub discard: DiscardFn,
}

/// Stateful SABR byte-range fetcher shared across a download's lifetime.
pub struct SabrSession {
    state: Mutex<SessionState>,
    pub itag: u32,
    pub last_modified: u64,
    length: i64,
    user_agent: String,
    transport: CancelTransport,
    tokens: TokenHooks,
    reload: Reload,
}

impl SabrSession {
    pub fn new(
        url: String,
        itag: u32,
        length: u64,
        user_agent: String,
        details: SabrDetails,
        tokens: TokenHooks,
        reload: Reload,
    ) -> Self {
        let initial_token = super::po_token::cached_token(&details.video_id)
            .and_then(|token| decode_base64url(&token));
        let session = Self::with_cancel_transport(
            url,
            itag,
            length,
            user_agent,
            details,
            Box::new(live_transport),
            tokens,
            reload,
        );
        if let Some(token) = initial_token {
            session.lock().token = Some(token);
        }
        session
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn with_transport(
        url: String,
        itag: u32,
        length: u64,
        user_agent: String,
        details: SabrDetails,
        transport: Transport,
        tokens: TokenHooks,
        reload: Reload,
    ) -> Self {
        Self::with_cancel_transport(
            url,
            itag,
            length,
            user_agent,
            details,
            Box::new(move |url, ua, body, _cancel| transport(url, ua, body)),
            tokens,
            reload,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn with_cancel_transport(
        url: String,
        itag: u32,
        length: u64,
        user_agent: String,
        details: SabrDetails,
        transport: CancelTransport,
        tokens: TokenHooks,
        reload: Reload,
    ) -> Self {
        let last_modified = details.last_modified;
        let format_pb = encode_format_pb(itag, &details);
        Self {
            state: Mutex::new(SessionState {
                url,
                details,
                format_pb,
                cookie: None,
                contexts: SabrContexts::default(),
                requests: 0,
                segments: BTreeMap::new(),
                init_length: None,
                token: None,
                leftover: None,
                continuation: None,
                active: None,
                delivery_id: 0,
            }),
            itag,
            last_modified,
            length: i64::try_from(length).unwrap_or(i64::MAX),
            user_agent,
            transport,
            tokens,
            reload,
        }
    }

    fn lock(&self) -> MutexGuard<'_, SessionState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    fn save_continuation(
        &self,
        run: Option<Run>,
        run_byte_end: Option<i64>,
        leftover: Option<Leftover>,
        delivery_id: u64,
        cancel: &Arc<Cancel>,
    ) {
        self.save_state(run, run_byte_end, leftover, None, delivery_id, cancel);
    }

    fn save_state(
        &self,
        run: Option<Run>,
        run_byte_end: Option<i64>,
        leftover: Option<Leftover>,
        active: Option<ActiveStream>,
        delivery_id: u64,
        cancel: &Arc<Cancel>,
    ) {
        if cancel.is_cancelled() {
            return;
        }
        let replaced_active = {
            let mut state = self.lock();
            if state.delivery_id != delivery_id {
                return;
            }
            state.leftover = leftover.filter(|l| !l.is_empty());
            state.continuation = match (run, run_byte_end) {
                (Some(run), Some(byte_end)) => Some(Continuation { run, byte_end }),
                _ => None,
            };
            std::mem::replace(&mut state.active, active)
        };
        drop(replaced_active);
    }

    /// Lets a parked response go so an idle download holds no stream; the next range then asks
    /// afresh, as once `ACTIVE_TTL` has passed.
    pub fn drop_parked(&self) {
        let parked = self.lock().active.take();
        drop(parked);
    }

    /// Streams `[start, end)` sequentially to `on_bytes` through `buf`, stopping
    /// early if `on_bytes` returns `false`, `cancel` fires, or `wait` cancels.
    pub fn fetch_range(
        &self,
        start: u64,
        end: u64,
        cancel: &Arc<Cancel>,
        buf: &mut [u8],
        mut on_bytes: impl FnMut(u64, &[u8]) -> bool,
        mut wait: impl FnMut(Duration) -> bool,
    ) -> Result<(), SabrError> {
        let mut at = i64::try_from(start).map_err(|_| SabrError::Malformed)?;
        let end = i64::try_from(end).unwrap_or(i64::MAX).min(self.length);
        if cancel.is_cancelled() || at >= end {
            return Ok(());
        }
        let (my_id, carried) = {
            let mut state = self.lock();
            state.delivery_id = state.delivery_id.wrapping_add(1);
            let id = state.delivery_id;
            let carried = state.leftover.as_mut().and_then(|l| l.take(at, end));
            if state.leftover.as_ref().is_some_and(Leftover::is_empty) {
                state.leftover = None;
            }
            (id, carried)
        };
        if let Some(carried) = carried {
            if !on_bytes(at as u64, &carried) {
                return Ok(());
            }
            at += carried.len() as i64;
            if at >= end {
                return Ok(());
            }
        }
        if cancel.is_cancelled() {
            return Ok(());
        }
        if self.lock().token.is_none() && !self.take_token(cancel) && cancel.is_cancelled() {
            return Ok(());
        }
        let (mut parked, stale_active, mut run, mut run_byte_end) = {
            let mut state = self.lock();
            let (parked, stale) = if state.delivery_id == my_id {
                match state.active.take() {
                    Some(active)
                        if active.next_byte == at && active.parked_at.elapsed() < ACTIVE_TTL =>
                    {
                        (Some(active), None)
                    }
                    other => (None, other),
                }
            } else {
                (None, None)
            };
            let (run, run_byte_end) = if let Some(active) = &parked {
                (active.run.clone(), active.run_byte_end)
            } else if state.delivery_id == my_id
                && let Some(cont) = state.continuation.as_ref().filter(|c| {
                    c.byte_end == at
                        || (c.byte_end < at
                            && state
                                .segments
                                .get(&c.byte_end)
                                .is_some_and(|seg| at < c.byte_end.saturating_add(seg.length)))
                })
            {
                (Some(cont.run.clone()), Some(cont.byte_end))
            } else {
                if state.delivery_id == my_id {
                    state.continuation = None;
                    state.leftover = None;
                }
                (None, None)
            };
            (parked, stale, run, run_byte_end)
        };
        drop(stale_active);
        let mut player_ms = run.as_ref().map_or_else(|| self.start_ms(at), |r| r.end_ms);
        let (mut stalls, mut restarts, mut rejections, mut reloads) = (0u32, 0u32, 0u32, 0u32);
        while at < end {
            if cancel.is_cancelled() {
                return Ok(());
            }
            let mut answer = Answer::default();
            let mut stopped = false;
            let resumed = parked.take();
            let was_resumed = resumed.is_some();
            let step_result = if let Some(active) = resumed {
                self.drain_stream(
                    active.stream,
                    active.ump,
                    active.segments,
                    active.pending_header,
                    active.pending_buf,
                    &mut at,
                    end,
                    &mut run,
                    &mut run_byte_end,
                    my_id,
                    &mut answer,
                    cancel,
                    buf,
                    &mut |off, slice| {
                        if !on_bytes(off, slice) {
                            stopped = true;
                            return false;
                        }
                        true
                    },
                )
            } else {
                let (url, body) = {
                    let mut state = self.lock();
                    state.requests += 1;
                    let number = state.requests;
                    let req = SabrRequest {
                        player_ms,
                        initialised: state.init_length.is_some_and(|len| at >= len),
                        run: run.as_ref(),
                        token: state.token.as_deref(),
                        cookie: state.cookie.as_deref(),
                        contexts: &state.contexts,
                    };
                    let body = req.encode_with_format(&state.format_pb, &state.details.config);
                    let url =
                        crate::http::set_raw_query_param(&state.url, "rn", &number.to_string());
                    (url, body)
                };
                self.read_one(
                    &url,
                    body,
                    &mut at,
                    end,
                    &mut run,
                    &mut run_byte_end,
                    my_id,
                    &mut answer,
                    cancel,
                    buf,
                    &mut |off, slice| {
                        if !on_bytes(off, slice) {
                            stopped = true;
                            return false;
                        }
                        true
                    },
                )
            };
            match step_result {
                Ok(()) => {}
                Err(SabrError::Cancelled) => return Ok(()),
                Err(SabrError::Io(_)) if was_resumed && !answer.progressed => {
                    // Parked H2 stream expired or was reset while idle; open a fresh POST.
                    if let Some(r) = &run {
                        player_ms = r.end_ms;
                    }
                    continue;
                }
                Err(SabrError::Status(403)) if reloads < 2 => answer.reload = true,
                Err(SabrError::Status(code)) if is_transient_status(code) => {
                    answer.backoff_ms = (1000u64 << stalls.min(4)).min(MAX_BACKOFF_MS);
                }
                Err(e) => return Err(e),
            }
            if stopped || cancel.is_cancelled() || at >= end {
                return Ok(());
            }
            if was_resumed
                && !answer.progressed
                && !answer.reload
                && answer.restart.is_none()
                && !answer.rejected
                && !answer.pending
                && answer.backoff_ms == 0
            {
                // Parked H2 stream was already at EOF; seamlessly send the next POST.
                if let Some(r) = &run {
                    player_ms = r.end_ms;
                }
                continue;
            }
            if answer.reload {
                reloads += 1;
                if reloads > 2 {
                    return Err(SabrError::Refused);
                }
                let (fresh_url, fresh_details) = match (self.reload)(cancel) {
                    Ok(fresh) => fresh,
                    Err(SabrError::Cancelled) => return Ok(()),
                    Err(e) => return Err(e),
                };
                run = None;
                run_byte_end = None;
                let fresh_format = encode_format_pb(self.itag, &fresh_details);
                let old_active = {
                    let mut state = self.lock();
                    state.url = fresh_url;
                    state.details = fresh_details;
                    state.format_pb = fresh_format;
                    state.cookie = None;
                    state.contexts = SabrContexts::default();
                    if state.delivery_id == my_id {
                        state.continuation = None;
                        state.leftover = None;
                        state.active.take()
                    } else {
                        None
                    }
                };
                drop(old_active);
                continue;
            }
            if let Some(earlier) = answer.restart {
                restarts += 1;
                if restarts > MAX_RESTARTS {
                    return Err(SabrError::Stalled);
                }
                player_ms = earlier;
                run = None;
                run_byte_end = None;
                let old_active = {
                    let mut state = self.lock();
                    if state.delivery_id == my_id {
                        state.continuation = None;
                        state.leftover = None;
                        state.active.take()
                    } else {
                        None
                    }
                };
                drop(old_active);
                continue;
            }
            if answer.rejected {
                rejections += 1;
                if rejections >= 3 {
                    (self.tokens.discard)();
                    return Err(SabrError::Refused);
                }
                if rejections == 2 {
                    (self.tokens.discard)();
                }
                if !self.take_token(cancel) {
                    return if cancel.is_cancelled() {
                        Ok(())
                    } else {
                        Err(SabrError::Refused)
                    };
                }
            } else if answer.pending && self.lock().token.is_none() {
                self.take_token(cancel);
                if cancel.is_cancelled() {
                    return Ok(());
                }
            }
            if answer.progressed {
                stalls = 0;
                reloads = 0;
            } else {
                stalls += 1;
            }
            if stalls > MAX_STALLS {
                return Err(SabrError::Stalled);
            }
            if let Some(run) = &run {
                player_ms = run.end_ms;
            }
            if answer.backoff_ms > 0 {
                let ms = answer.backoff_ms.min(MAX_BACKOFF_MS);
                if !wait(Duration::from_millis(ms)) {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn read_one(
        &self,
        url: &str,
        body: Vec<u8>,
        at: &mut i64,
        end: i64,
        run: &mut Option<Run>,
        run_byte_end: &mut Option<i64>,
        delivery_id: u64,
        answer: &mut Answer,
        cancel: &Arc<Cancel>,
        buf: &mut [u8],
        on_bytes: &mut impl FnMut(u64, &[u8]) -> bool,
    ) -> Result<(), SabrError> {
        let (status, stream) = (self.transport)(url, &self.user_agent, body, cancel)?;
        if status != 200 {
            return Err(SabrError::Status(status));
        }
        self.drain_stream(
            stream,
            StreamingUmp::default(),
            Vec::with_capacity(2),
            None,
            Vec::new(),
            at,
            end,
            run,
            run_byte_end,
            delivery_id,
            answer,
            cancel,
            buf,
            on_bytes,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn drain_stream(
        &self,
        mut stream: Box<dyn io::Read + Send>,
        mut ump: StreamingUmp,
        mut segments: Vec<(usize, MediaHeader, i64)>,
        pending_header: Option<MediaHeader>,
        mut pending_buf: Vec<u8>,
        at: &mut i64,
        end: i64,
        run: &mut Option<Run>,
        run_byte_end: &mut Option<i64>,
        delivery_id: u64,
        answer: &mut Answer,
        cancel: &Arc<Cancel>,
        buf: &mut [u8],
        on_bytes: &mut impl FnMut(u64, &[u8]) -> bool,
    ) -> Result<(), SabrError> {
        let mut leftover: Option<Leftover> = None;
        let mut finishing_id: Option<usize> = None;
        let mut pending_drained = pending_buf.is_empty();

        if let Some(header) = pending_header {
            {
                let mut state = self.lock();
                if header.is_init {
                    state.init_length = Some(header.length);
                } else if header.sequence.is_some() {
                    state.record_segment(header.start, header.length, header.start_ms);
                }
            }
            if !header.is_init && header.start > *at {
                answer.restart = Some(self.start_ms(*at));
                return Ok(());
            }
            if let Some(slot) = segments.iter_mut().find(|(id, _, _)| *id == header.id) {
                slot.1 = header;
                slot.2 = 0;
            } else {
                segments.push((header.id, header, 0));
            }
        }

        loop {
            if cancel.is_cancelled() {
                return Err(SabrError::Cancelled);
            }
            let (from_pending, n) = if !pending_drained {
                pending_drained = true;
                (true, pending_buf.len())
            } else {
                if !pending_buf.is_empty() {
                    pending_buf.clear();
                }
                let n = match stream.read(buf) {
                    Ok(n) => n,
                    Err(_) if cancel.is_cancelled() => return Err(SabrError::Cancelled),
                    Err(e) => {
                        self.save_state(
                            run.clone(),
                            *run_byte_end,
                            leftover,
                            None,
                            delivery_id,
                            cancel,
                        );
                        return Err(SabrError::Io(e));
                    }
                };
                if n == 0 {
                    break;
                }
                (false, n)
            };
            let chunk: &[u8] = if from_pending {
                &pending_buf[..n]
            } else {
                &buf[..n]
            };
            let mut pos = 0;
            while let Some(step) = ump.next_step(chunk, &mut pos)? {
                match step {
                    UmpStep::Media {
                        id,
                        start,
                        end: s_end,
                    } => {
                        let Some((_, header, received)) =
                            segments.iter_mut().find(|(seg_id, _, _)| *seg_id == id)
                        else {
                            continue;
                        };
                        let media = &chunk[start..s_end];
                        let media_len =
                            i64::try_from(media.len()).map_err(|_| SabrError::Malformed)?;
                        let position = header
                            .start
                            .checked_add(*received)
                            .ok_or(SabrError::Malformed)?;
                        let next_received = received
                            .checked_add(media_len)
                            .ok_or(SabrError::Malformed)?;
                        if next_received > header.length {
                            return Err(SabrError::Malformed);
                        }
                        *received = next_received;
                        if *at < end {
                            if position > *at {
                                return Err(SabrError::Malformed);
                            }
                            let skip = (*at - position) as usize;
                            if skip < media.len() {
                                let take = media.len().min((end - position) as usize);
                                if !on_bytes(*at as u64, &media[skip..take]) {
                                    return Ok(());
                                }
                                *at = position + take as i64;
                                answer.progressed = true;
                                if *at >= end {
                                    finishing_id = Some(id);
                                    let extra = &media[take..];
                                    if !extra.is_empty() {
                                        let keep = extra.len().min(MAX_BUFFERED);
                                        leftover = Some(Leftover {
                                            start: end,
                                            data: extra[..keep].to_vec(),
                                            cursor: 0,
                                        });
                                        if keep >= MAX_BUFFERED {
                                            self.save_state(
                                                run.clone(),
                                                *run_byte_end,
                                                leftover,
                                                None,
                                                delivery_id,
                                                cancel,
                                            );
                                            return Ok(());
                                        }
                                    }
                                }
                            }
                        } else if finishing_id == Some(id) {
                            let expected = leftover.as_ref().map_or(end, Leftover::end);
                            let buffered = leftover.as_ref().map_or(0, Leftover::available);
                            if position != expected
                                || buffered.saturating_add(media.len()) > MAX_BUFFERED
                            {
                                self.save_state(
                                    run.clone(),
                                    *run_byte_end,
                                    leftover,
                                    None,
                                    delivery_id,
                                    cancel,
                                );
                                return Ok(());
                            }
                            if !media.is_empty() {
                                match &mut leftover {
                                    Some(held) => held.data.extend_from_slice(media),
                                    None => {
                                        leftover = Some(Leftover {
                                            start: end,
                                            data: media.to_vec(),
                                            cursor: 0,
                                        });
                                    }
                                }
                            }
                        }
                    }
                    UmpStep::Control(part_type) => match part_type {
                        part::MEDIA_HEADER => {
                            let Some(header) = MediaHeader::parse(ump.part_buf()) else {
                                continue;
                            };
                            if header.itag != self.itag {
                                continue;
                            }
                            if *at >= end {
                                let next_byte = leftover.as_ref().map_or(end, Leftover::end);
                                let rem = if pos < chunk.len() {
                                    chunk[pos..].to_vec()
                                } else {
                                    Vec::new()
                                };
                                let active = ActiveStream {
                                    stream,
                                    ump,
                                    segments,
                                    pending_header: Some(header),
                                    pending_buf: rem,
                                    run: run.clone(),
                                    run_byte_end: *run_byte_end,
                                    next_byte,
                                    parked_at: Instant::now(),
                                };
                                self.save_state(
                                    run.clone(),
                                    *run_byte_end,
                                    leftover,
                                    Some(active),
                                    delivery_id,
                                    cancel,
                                );
                                return Ok(());
                            }
                            {
                                let mut state = self.lock();
                                if header.is_init {
                                    state.init_length = Some(header.length);
                                } else if header.sequence.is_some() {
                                    state.record_segment(
                                        header.start,
                                        header.length,
                                        header.start_ms,
                                    );
                                }
                            }
                            if !header.is_init && header.start > *at {
                                answer.restart = Some(self.start_ms(*at));
                                return Ok(());
                            }
                            if let Some(slot) =
                                segments.iter_mut().find(|(id, _, _)| *id == header.id)
                            {
                                slot.1 = header;
                                slot.2 = 0;
                            } else {
                                segments.push((header.id, header, 0));
                            }
                        }
                        part::MEDIA_END => {
                            let mut index = 0;
                            let Some(id) = ump_varint(ump.part_buf(), &mut index) else {
                                continue;
                            };
                            let Some(seg_idx) =
                                segments.iter().position(|(seg_id, _, _)| *seg_id == id)
                            else {
                                continue;
                            };
                            let (_, header, received) = segments.swap_remove(seg_idx);
                            if received != header.length {
                                return Err(SabrError::Malformed);
                            }
                            if let Some(seq) = header.sequence {
                                let finish = header.start_ms.saturating_add(header.duration_ms);
                                let byte_end = header.start.saturating_add(header.length);
                                match run {
                                    Some(held) if seq == held.last + 1 => {
                                        held.last = seq;
                                        held.end_ms = finish;
                                        *run_byte_end = Some(byte_end);
                                        answer.progressed = true;
                                    }
                                    Some(held) if seq <= held.last => {}
                                    _ => {
                                        *run = Some(Run {
                                            first: seq,
                                            last: seq,
                                            start_ms: header.start_ms,
                                            end_ms: finish,
                                        });
                                        *run_byte_end = Some(byte_end);
                                        answer.progressed = true;
                                    }
                                }
                            }
                            if *at >= end && (finishing_id.is_none() || finishing_id == Some(id)) {
                                let next_byte = leftover.as_ref().map_or(end, Leftover::end);
                                let rem = if pos < chunk.len() {
                                    chunk[pos..].to_vec()
                                } else {
                                    Vec::new()
                                };
                                let active = ActiveStream {
                                    stream,
                                    ump,
                                    segments,
                                    pending_header: None,
                                    pending_buf: rem,
                                    run: run.clone(),
                                    run_byte_end: *run_byte_end,
                                    next_byte,
                                    parked_at: Instant::now(),
                                };
                                self.save_state(
                                    run.clone(),
                                    *run_byte_end,
                                    leftover,
                                    Some(active),
                                    delivery_id,
                                    cancel,
                                );
                                return Ok(());
                            }
                        }
                        part::NEXT_REQUEST_POLICY => {
                            let (mut backoff, mut cookie, mut valid) = (None, None, true);
                            for entry in iter_fields(ump.part_buf()) {
                                match entry {
                                    Ok((4, PbValue::Varint(v))) if backoff.is_none() => {
                                        backoff = Some(v);
                                    }
                                    Ok((7, PbValue::Bytes(b))) if cookie.is_none() => {
                                        cookie = Some(b);
                                    }
                                    Ok(_) => {}
                                    Err(()) => {
                                        valid = false;
                                        break;
                                    }
                                }
                            }
                            if valid {
                                answer.backoff_ms = backoff.unwrap_or(0).min(MAX_BACKOFF_MS);
                                if let Some(cookie) = cookie {
                                    self.lock().cookie = Some(cookie.to_vec());
                                }
                            }
                        }
                        part::PROTECTION_STATUS => {
                            let (mut status, mut valid) = (None, true);
                            for entry in iter_fields(ump.part_buf()) {
                                match entry {
                                    Ok((1, PbValue::Varint(v))) if status.is_none() => {
                                        status = Some(v);
                                    }
                                    Ok(_) => {}
                                    Err(()) => {
                                        valid = false;
                                        break;
                                    }
                                }
                            }
                            let status = valid.then_some(status).flatten();
                            answer.pending = status == Some(2);
                            answer.rejected = status == Some(3);
                        }
                        part::REDIRECT => {
                            let mut url_bytes = None;
                            for entry in iter_fields(ump.part_buf()) {
                                match entry {
                                    Ok((1, PbValue::Bytes(b))) if url_bytes.is_none() => {
                                        url_bytes = Some(b);
                                    }
                                    Ok(_) => {}
                                    Err(()) => return Err(SabrError::Malformed),
                                }
                            }
                            let redirect = url_bytes
                                .and_then(|b| std::str::from_utf8(b).ok())
                                .and_then(|s| Url::parse(s).ok())
                                .filter(|u| crate::http::within(u, &["googlevideo.com"]))
                                .ok_or(SabrError::Malformed)?;
                            self.lock().url = redirect.into();
                        }
                        part::CONTEXT_UPDATE => self.lock().contexts.update(ump.part_buf()),
                        part::CONTEXT_POLICY => self.lock().contexts.apply_policy(ump.part_buf()),
                        part::RELOAD_PLAYER => answer.reload = true,
                        part::ERROR => return Err(SabrError::Server),
                        _ => {}
                    },
                }
            }
        }
        if *at >= end {
            self.save_state(
                run.clone(),
                *run_byte_end,
                leftover,
                None,
                delivery_id,
                cancel,
            );
            return Ok(());
        }
        if !ump.is_at_part_boundary() {
            self.save_state(
                run.clone(),
                *run_byte_end,
                leftover,
                None,
                delivery_id,
                cancel,
            );
            return Err(SabrError::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "SABR stream ended mid-part",
            )));
        }
        Ok(())
    }

    fn start_ms(&self, offset: i64) -> i64 {
        if offset <= 0 {
            return 0;
        }
        let (after, duration_ms) = {
            let state = self.lock();
            if let Some((&start, &seg)) = state.segments.range(..=offset).next_back()
                && offset < start.saturating_add(seg.length)
            {
                return seg.start_ms;
            }
            let after = state
                .segments
                .range((Bound::Excluded(offset), Bound::Unbounded))
                .next()
                .map(|(&start, &seg)| (start, seg));
            (after, state.details.duration_ms)
        };
        let length = self.length.max(1);
        let ms_of = |bytes: i64| ((bytes as i128 * duration_ms as i128) / length as i128) as i64;
        let guess = after.map_or_else(
            || ms_of(offset),
            |(start, seg)| seg.start_ms - ms_of(start - offset),
        );
        (guess - LEAD_MS).max(0)
    }

    fn take_token(&self, cancel: &Arc<Cancel>) -> bool {
        if cancel.is_cancelled() {
            return false;
        }
        let video_id = self.lock().details.video_id.clone();
        match (self.tokens.token)(&video_id, cancel).and_then(|token| decode_base64url(&token)) {
            Some(bytes) => {
                self.lock().token = Some(bytes);
                true
            }
            None => {
                if !cancel.is_cancelled() {
                    self.lock().token = None;
                    log::info!("{video_id}: SABR goes on without a PO token");
                }
                false
            }
        }
    }
}

fn is_transient_status(code: u16) -> bool {
    matches!(code, 408 | 429 | 500 | 502 | 503 | 504)
}

fn live_transport(
    url: &str,
    user_agent: &str,
    body: Vec<u8>,
    cancel: &Arc<Cancel>,
) -> Result<(u16, Box<dyn io::Read + Send>), SabrError> {
    if cancel.is_cancelled() {
        return Err(SabrError::Cancelled);
    }
    if !Url::parse(url).is_ok_and(|url| crate::http::within(&url, &["googlevideo.com"])) {
        return Err(SabrError::Malformed);
    }
    let body = bytes::Bytes::from(body);
    let request = |url: &str| {
        crate::http::googlevideo_client()
            .post(url)
            .header(CONTENT_TYPE, "application/x-protobuf")
            .header(ACCEPT, "application/vnd.yt-ump")
            .header(ACCEPT_ENCODING, "identity")
            .header(USER_AGENT, user_agent)
            .body(body.clone())
    };
    // Only POST-preserving redirects.
    let follows = |s: reqwest::StatusCode| matches!(s.as_u16(), 307 | 308);
    match follow_googlevideo(url, request, follows, None, Some(cancel)) {
        Ok(response) => Ok((response.status().as_u16(), Box::new(response))),
        Err(_) if cancel.is_cancelled() => Err(SabrError::Cancelled),
        Err(HopError::Send(e)) => Err(SabrError::Io(io::Error::other(e.to_string()))),
        Err(HopError::Refused(_)) => Err(SabrError::Malformed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    use crate::proto::parse_fields;
    use crate::streams::head::googlevideo_hop;

    fn first_varint(fields: &[(u64, PbValue<'_>)], number: u64) -> Option<u64> {
        fields.iter().find_map(|(n, v)| match (*n == number, v) {
            (true, PbValue::Varint(val)) => Some(*val),
            _ => None,
        })
    }

    fn first_bytes<'a>(fields: &[(u64, PbValue<'a>)], number: u64) -> Option<&'a [u8]> {
        fields.iter().find_map(|(n, v)| match (*n == number, v) {
            (true, PbValue::Bytes(val)) => Some(*val),
            _ => None,
        })
    }

    fn write_ump_varint(buf: &mut Vec<u8>, value: usize) {
        if value < 0x80 {
            buf.push(value as u8);
        } else if value < 0x4000 {
            buf.push(0x80 | (value & 0x3F) as u8);
            buf.push((value >> 6) as u8);
        } else if value < 0x20_0000 {
            buf.push(0xC0 | (value & 0x1F) as u8);
            buf.push(((value >> 5) & 0xFF) as u8);
            buf.push((value >> 13) as u8);
        } else if value < 0x1000_0000 {
            buf.push(0xE0 | (value & 0x0F) as u8);
            buf.push(((value >> 4) & 0xFF) as u8);
            buf.push(((value >> 12) & 0xFF) as u8);
            buf.push((value >> 20) as u8);
        } else {
            buf.push(0xF0);
            buf.extend_from_slice(&(value as u32).to_le_bytes());
        }
    }

    fn write_part(buf: &mut Vec<u8>, kind: usize, payload: &[u8]) {
        write_ump_varint(buf, kind);
        write_ump_varint(buf, payload.len());
        buf.extend_from_slice(payload);
    }

    // Feeds one read buffer to the parser, copying out `(kind, media id, bytes)` per step.
    fn ump_steps(
        ump: &mut StreamingUmp,
        chunk: &[u8],
    ) -> Result<Vec<(usize, usize, Vec<u8>)>, SabrError> {
        let (mut steps, mut pos) = (Vec::new(), 0);
        while let Some(step) = ump.next_step(chunk, &mut pos)? {
            steps.push(match step {
                UmpStep::Control(kind) => (kind, 0, ump.part_buf().to_vec()),
                UmpStep::Media { id, start, end } => (part::MEDIA, id, chunk[start..end].to_vec()),
            });
        }
        Ok(steps)
    }

    fn media_header_pb(h: &MediaHeader) -> Vec<u8> {
        let mut out = Vec::new();
        push_varint_field(&mut out, 1, h.id as u64);
        push_varint_field(&mut out, 3, u64::from(h.itag));
        push_varint_field(&mut out, 6, h.start as u64);
        if h.is_init {
            push_varint_field(&mut out, 8, 1);
        }
        if let Some(seq) = h.sequence {
            push_varint_field(&mut out, 9, seq as u64);
        }
        push_varint_field(&mut out, 11, h.start_ms as u64);
        push_varint_field(&mut out, 12, h.duration_ms as u64);
        push_varint_field(&mut out, 14, h.length as u64);
        out
    }

    fn details() -> SabrDetails {
        SabrDetails {
            video_id: "dQw4w9WgXcQ".into(),
            last_modified: 1_700_000_000,
            xtags: Some("acont=original".into()),
            config: vec![9, 8, 7],
            duration_ms: 10_000,
        }
    }

    #[test]
    fn decodes_all_five_ump_varint_widths_and_parts() {
        for value in [
            0,
            1,
            127,
            128,
            16_383,
            16_384,
            2_097_151,
            2_097_152,
            0x1234_5678,
        ] {
            let mut raw = Vec::new();
            write_ump_varint(&mut raw, value);
            let mut at = 0;
            assert_eq!(ump_varint(&raw, &mut at), Some(value));
            assert_eq!(at, raw.len());
        }
        let mut wire = Vec::new();
        write_part(&mut wire, 20, b"abc");
        // A media part opens with its header id (2) before the bytes.
        write_part(&mut wire, 21, b"\x02efgh");
        let mut ump = StreamingUmp::default();
        assert!(ump_steps(&mut ump, &wire[..4]).unwrap().is_empty());
        assert!(!ump.is_at_part_boundary());
        assert_eq!(
            ump_steps(&mut ump, &wire[4..]).unwrap(),
            [(20, 0, b"abc".to_vec()), (21, 2, b"efgh".to_vec())]
        );
        assert!(ump.is_at_part_boundary());
        // A fresh read after a finished part starts the next one cleanly.
        assert_eq!(
            ump_steps(&mut ump, &wire).unwrap(),
            [(20, 0, b"abc".to_vec()), (21, 2, b"efgh".to_vec())]
        );

        let mut huge = Vec::new();
        write_ump_varint(&mut huge, 21);
        write_ump_varint(&mut huge, MAX_PART + 1);
        let mut ump = StreamingUmp::default();
        assert!(matches!(
            ump_steps(&mut ump, &huge),
            Err(SabrError::Malformed)
        ));
        // The same header split byte by byte waits for its size, then refuses it.
        let mut ump = StreamingUmp::default();
        let (last, head) = huge.split_last().unwrap();
        for byte in head {
            assert!(
                ump_steps(&mut ump, std::slice::from_ref(byte))
                    .unwrap()
                    .is_empty()
            );
        }
        assert!(matches!(
            ump_steps(&mut ump, std::slice::from_ref(last)),
            Err(SabrError::Malformed)
        ));
    }

    #[test]
    fn encodes_sabr_request_protobuf_fields() {
        let run = Run {
            first: 1,
            last: 2,
            start_ms: 0,
            end_ms: 4000,
        };
        let mut contexts = SabrContexts::default();
        contexts.held.insert(7, vec![6]);
        contexts.active.insert(7);
        contexts.held.insert(8, vec![]);
        let req = SabrRequest {
            player_ms: 4000,
            initialised: true,
            run: Some(&run),
            token: Some(&[1, 2, 3]),
            cookie: Some(&[4, 5]),
            contexts: &contexts,
        };
        let encoded = req.encode(251, &details());
        let fields = parse_fields(&encoded).unwrap();
        let state = parse_fields(first_bytes(&fields, 1).unwrap()).unwrap();
        assert_eq!(first_varint(&state, 28), Some(4000));
        assert_eq!(first_varint(&state, 40), Some(1));
        assert!(first_bytes(&fields, 2).is_some(), "initialised format");
        assert!(first_bytes(&fields, 3).is_some(), "buffered range");
        assert_eq!(first_bytes(&fields, 5), Some(&[9, 8, 7][..]));
        let format = parse_fields(first_bytes(&fields, 16).unwrap()).unwrap();
        assert_eq!(first_varint(&format, 1), Some(251));
        assert_eq!(first_varint(&format, 2), Some(1_700_000_000));
        assert_eq!(first_bytes(&format, 3), Some(&b"acont=original"[..]));
        let ctx = parse_fields(first_bytes(&fields, 19).unwrap()).unwrap();
        assert_eq!(first_bytes(&ctx, 2), Some(&[1, 2, 3][..]));
        assert_eq!(first_bytes(&ctx, 3), Some(&[4, 5][..]));
        assert_eq!(first_varint(&ctx, 6), Some(8));

        // Overlapping segment timestamps saturate duration to 0 instead of wrapping.
        let overlap = Run {
            first: 1,
            last: 1,
            start_ms: 5000,
            end_ms: 3000,
        };
        let req = SabrRequest {
            run: Some(&overlap),
            ..req
        };
        let encoded = req.encode(251, &details());
        let fields = parse_fields(&encoded).unwrap();
        let buffered = parse_fields(first_bytes(&fields, 3).unwrap()).unwrap();
        assert_eq!(first_varint(&buffered, 3), Some(0));
    }

    #[test]
    fn streams_sabr_media_and_rejects_off_domain_redirects() {
        let mut reply = Vec::new();
        let hdr = media_header_pb(&MediaHeader {
            id: 1,
            itag: 251,
            is_init: true,
            sequence: None,
            start: 0,
            length: 4,
            start_ms: 0,
            duration_ms: 0,
        });
        write_part(&mut reply, part::MEDIA_HEADER, &hdr);
        let mut media = Vec::new();
        write_ump_varint(&mut media, 1);
        media.extend_from_slice(b"INIT");
        write_part(&mut reply, part::MEDIA, &media);
        let mut end = Vec::new();
        write_ump_varint(&mut end, 1);
        write_part(&mut reply, part::MEDIA_END, &end);

        let hdr2 = media_header_pb(&MediaHeader {
            id: 2,
            itag: 251,
            is_init: false,
            sequence: Some(1),
            start: 4,
            length: 6,
            start_ms: 0,
            duration_ms: 1000,
        });
        write_part(&mut reply, part::MEDIA_HEADER, &hdr2);
        let mut media2 = Vec::new();
        write_ump_varint(&mut media2, 2);
        media2.extend_from_slice(b"ABCDEF");
        write_part(&mut reply, part::MEDIA, &media2);
        let mut end2 = Vec::new();
        write_ump_varint(&mut end2, 2);
        write_part(&mut reply, part::MEDIA_END, &end2);

        let reply_bytes = reply.clone();
        let session = SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback?sparams=a%2Cb".into(),
            251,
            10,
            "ua".into(),
            details(),
            Box::new(move |url, _, _| {
                assert!(url.contains("sparams=a%2Cb&rn=1"));
                Ok((200, Box::new(io::Cursor::new(reply_bytes.clone()))))
            }),
            TokenHooks {
                token: Box::new(|_, _| Some("AQID".into())),
                discard: Box::new(|| {}),
            },
            Box::new(|_| Err(SabrError::Refused)),
        );
        let cancel = Arc::new(Cancel::default());
        let mut buf = [0u8; 4096];
        let mut out = Vec::new();
        session
            .fetch_range(
                2,
                8,
                &cancel,
                &mut buf,
                |_, slice| {
                    out.extend_from_slice(slice);
                    true
                },
                |_| true,
            )
            .unwrap();
        assert_eq!(out, b"ITABCD");

        // Rejects redirect outside googlevideo.com.
        let mut bad_redirect = Vec::new();
        let mut redir_pb = Vec::new();
        push_bytes_field(&mut redir_pb, 1, b"https://evil.example/videoplayback");
        write_part(&mut bad_redirect, part::REDIRECT, &redir_pb);
        let session = SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            10,
            "ua".into(),
            details(),
            Box::new(move |_, _, _| Ok((200, Box::new(io::Cursor::new(bad_redirect.clone()))))),
            TokenHooks {
                token: Box::new(|_, _| Some("AQID".into())),
                discard: Box::new(|| {}),
            },
            Box::new(|_| Err(SabrError::Refused)),
        );
        assert!(matches!(
            session.fetch_range(0, 10, &cancel, &mut buf, |_, _| true, |_| true),
            Err(SabrError::Malformed)
        ));

        let base = "https://rr1.googlevideo.com/videoplayback?a=1";
        assert!(googlevideo_hop(base, "https://rr2.googlevideo.com/videoplayback").is_ok());
        assert!(googlevideo_hop(base, "/videoplayback?b=2").is_ok());
        assert!(googlevideo_hop(base, "https://www.youtube.com/watch").is_err());
        assert!(googlevideo_hop(base, "http://rr2.googlevideo.com/videoplayback").is_err());
    }

    #[test]
    fn reloads_on_part_46_and_discards_after_protection_rejections() {
        let reloads = Arc::new(AtomicUsize::new(0));
        let reloads_cb = Arc::clone(&reloads);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);

        let session = SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            4,
            "ua".into(),
            details(),
            Box::new(move |url, _, _| {
                let n = calls_cb.fetch_add(1, Ordering::Relaxed);
                let mut wire = Vec::new();
                if n == 0 {
                    write_part(&mut wire, part::RELOAD_PLAYER, &[]);
                } else {
                    assert!(url.starts_with("https://rr2.googlevideo.com/"));
                    let hdr = media_header_pb(&MediaHeader {
                        id: 1,
                        itag: 251,
                        is_init: true,
                        sequence: None,
                        start: 0,
                        length: 4,
                        start_ms: 0,
                        duration_ms: 0,
                    });
                    write_part(&mut wire, part::MEDIA_HEADER, &hdr);
                    let mut m = Vec::new();
                    write_ump_varint(&mut m, 1);
                    m.extend_from_slice(b"DONE");
                    write_part(&mut wire, part::MEDIA, &m);
                }
                Ok((200, Box::new(io::Cursor::new(wire))))
            }),
            TokenHooks {
                token: Box::new(|_, _| Some("AQID".into())),
                discard: Box::new(|| {}),
            },
            Box::new(move |_| {
                reloads_cb.fetch_add(1, Ordering::Relaxed);
                Ok((
                    "https://rr2.googlevideo.com/videoplayback".into(),
                    details(),
                ))
            }),
        );
        let cancel = Arc::new(Cancel::default());
        let mut buf = [0u8; 4096];
        let mut got = Vec::new();
        session
            .fetch_range(
                0,
                4,
                &cancel,
                &mut buf,
                |_, s| {
                    got.extend_from_slice(s);
                    true
                },
                |_| true,
            )
            .unwrap();
        assert_eq!(got, b"DONE");
        assert_eq!(reloads.load(Ordering::Relaxed), 1);

        // Protection status 3 discards tokens on 2nd and 3rd rejections and fails Refused.
        let discards = Arc::new(AtomicUsize::new(0));
        let discards_cb = Arc::clone(&discards);
        let mut rejected = Vec::new();
        let mut prot = Vec::new();
        push_varint_field(&mut prot, 1, 3);
        write_part(&mut rejected, part::PROTECTION_STATUS, &prot);
        let session = SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            4,
            "ua".into(),
            details(),
            Box::new(move |_, _, _| Ok((200, Box::new(io::Cursor::new(rejected.clone()))))),
            TokenHooks {
                token: Box::new(|_, _| Some("AQID".into())),
                discard: Box::new(move || {
                    discards_cb.fetch_add(1, Ordering::Relaxed);
                }),
            },
            Box::new(|_| Err(SabrError::Refused)),
        );
        assert!(matches!(
            session.fetch_range(0, 4, &cancel, &mut buf, |_, _| true, |_| true),
            Err(SabrError::Refused)
        ));
        assert_eq!(discards.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn context_update_and_policy_follow_write_rules() {
        let mut ctx = SabrContexts::default();
        let mut upd = Vec::new();
        push_varint_field(&mut upd, 1, 5);
        push_bytes_field(&mut upd, 3, b"first");
        push_varint_field(&mut upd, 4, 1);
        ctx.update(&upd);
        assert_eq!(ctx.sent(), vec![(5, b"first".to_vec())]);

        // Policy 2 keeps existing value.
        let mut keep = Vec::new();
        push_varint_field(&mut keep, 1, 5);
        push_bytes_field(&mut keep, 3, b"second");
        push_varint_field(&mut keep, 5, 2);
        ctx.update(&keep);
        assert_eq!(ctx.sent(), vec![(5, b"first".to_vec())]);

        // Discard moves it to unsent; delete drops it completely.
        let mut pol = Vec::new();
        push_varint_field(&mut pol, 2, 5);
        ctx.apply_policy(&pol);
        assert!(ctx.sent().is_empty());
        assert_eq!(ctx.unsent(), vec![5]);

        let mut del = Vec::new();
        let mut packed = Vec::new();
        push_varint(&mut packed, 5);
        push_bytes_field(&mut del, 3, &packed);
        ctx.apply_policy(&del);
        assert!(ctx.unsent().is_empty());
    }

    #[test]
    fn eof_mid_part_is_reported_as_connection_loss() {
        let mut cut = Vec::new();
        write_ump_varint(&mut cut, part::MEDIA);
        write_ump_varint(&mut cut, 100);
        cut.extend_from_slice(&[1, 2, 3]);
        let session = SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            10,
            "ua".into(),
            details(),
            Box::new(move |_, _, _| Ok((200, Box::new(io::Cursor::new(cut.clone()))))),
            TokenHooks {
                token: Box::new(|_, _| Some("AQID".into())),
                discard: Box::new(|| {}),
            },
            Box::new(|_| Err(SabrError::Refused)),
        );
        let cancel = Arc::new(Cancel::default());
        let mut buf = [0u8; 4096];
        let err = session
            .fetch_range(0, 10, &cancel, &mut buf, |_, _| true, |_| true)
            .unwrap_err();
        assert!(err.is_connection());
    }

    #[test]
    fn rejects_media_past_header_length_and_clamps_huge_backoff() {
        // Segment claims 3 bytes, server sends 5 -> Malformed immediately in part::MEDIA.
        let mut wire = Vec::new();
        let hdr = media_header_pb(&MediaHeader {
            id: 1,
            itag: 251,
            is_init: true,
            sequence: None,
            start: 0,
            length: 3,
            start_ms: 0,
            duration_ms: 0,
        });
        write_part(&mut wire, part::MEDIA_HEADER, &hdr);
        let mut m = Vec::new();
        write_ump_varint(&mut m, 1);
        m.extend_from_slice(b"12345");
        write_part(&mut wire, part::MEDIA, &m);
        let session = SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            10,
            "ua".into(),
            details(),
            Box::new(move |_, _, _| Ok((200, Box::new(io::Cursor::new(wire.clone()))))),
            TokenHooks {
                token: Box::new(|_, _| Some("AQID".into())),
                discard: Box::new(|| {}),
            },
            Box::new(|_| Err(SabrError::Refused)),
        );
        let cancel = Arc::new(Cancel::default());
        let mut buf = [0u8; 4096];
        assert!(matches!(
            session.fetch_range(0, 10, &cancel, &mut buf, |_, _| true, |_| true),
            Err(SabrError::Malformed)
        ));

        // Bit-63 backoff varint clamps to MAX_BACKOFF_MS instead of wrapping negative.
        let mut policy = Vec::new();
        push_varint_field(&mut policy, 4, u64::MAX);
        let mut backoff_wire = Vec::new();
        write_part(&mut backoff_wire, part::NEXT_REQUEST_POLICY, &policy);
        let session = SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            10,
            "ua".into(),
            details(),
            Box::new(move |_, _, _| Ok((200, Box::new(io::Cursor::new(backoff_wire.clone()))))),
            TokenHooks {
                token: Box::new(|_, _| Some("AQID".into())),
                discard: Box::new(|| {}),
            },
            Box::new(|_| Err(SabrError::Refused)),
        );
        let mut waited = None;
        session
            .fetch_range(
                0,
                10,
                &cancel,
                &mut buf,
                |_, _| true,
                |d| {
                    waited = Some(d);
                    false
                },
            )
            .unwrap();
        assert_eq!(waited, Some(Duration::from_millis(MAX_BACKOFF_MS)));
    }

    #[test]
    fn start_ms_finds_covering_or_next_segment_and_cancel_wakes_immediately() {
        let session = SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            10_000,
            "ua".into(),
            details(),
            Box::new(|_, _, _| panic!("cancelled fetch must not call transport")),
            TokenHooks {
                token: Box::new(|_, _| Some("AQID".into())),
                discard: Box::new(|| {}),
            },
            Box::new(|_| Err(SabrError::Refused)),
        );
        {
            let mut state = session.lock();
            state.record_segment(1000, 2000, 1500);
            state.record_segment(6000, 2000, 6000);
        }
        assert_eq!(session.start_ms(0), 0);
        assert_eq!(session.start_ms(2000), 1500, "inside segment 1");
        // Between segments: anchored to segment 3 (6000 ms - 2000 ms - LEAD_MS 2000 ms = 2000).
        assert_eq!(session.start_ms(4000), 2000);

        // Cancelled fetch returns immediately without touching transport, and async cancelled() wakes.
        let cancel = Arc::new(Cancel::default());
        cancel.cancel();
        let mut buf = [0u8; 64];
        session
            .fetch_range(0, 100, &cancel, &mut buf, |_, _| true, |_| true)
            .unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let c = Arc::new(Cancel::default());
        let c_bg = Arc::clone(&c);
        rt.block_on(async move {
            let waiter = tokio::spawn(async move {
                c_bg.cancelled().await;
            });
            tokio::task::yield_now().await;
            c.cancel();
            tokio::time::timeout(Duration::from_secs(1), waiter)
                .await
                .unwrap()
                .unwrap();
        });
    }

    fn write_segment(buf: &mut Vec<u8>, header: &MediaHeader, chunks: &[&[u8]], end_part: bool) {
        let hdr = media_header_pb(header);
        write_part(buf, part::MEDIA_HEADER, &hdr);
        for chunk in chunks {
            let mut media = Vec::new();
            write_ump_varint(&mut media, header.id);
            media.extend_from_slice(chunk);
            write_part(buf, part::MEDIA, &media);
        }
        if end_part {
            let mut end = Vec::new();
            write_ump_varint(&mut end, header.id);
            write_part(buf, part::MEDIA_END, &end);
        }
    }

    #[test]
    fn warm_followed_by_run_serves_segment_remainder_and_resumes_with_saved_run() {
        let mut resp1 = Vec::new();
        write_segment(
            &mut resp1,
            &MediaHeader {
                id: 1,
                itag: 251,
                is_init: true,
                sequence: None,
                start: 0,
                length: 4,
                start_ms: 0,
                duration_ms: 0,
            },
            &[b"INIT"],
            true,
        );
        write_segment(
            &mut resp1,
            &MediaHeader {
                id: 2,
                itag: 251,
                is_init: false,
                sequence: Some(1),
                start: 4,
                length: 10,
                start_ms: 0,
                duration_ms: 2000,
            },
            &[b"01234", b"56789"],
            true,
        );
        let mut resp2 = Vec::new();
        write_segment(
            &mut resp2,
            &MediaHeader {
                id: 3,
                itag: 251,
                is_init: false,
                sequence: Some(2),
                start: 14,
                length: 6,
                start_ms: 2000,
                duration_ms: 1500,
            },
            &[b"ABCDEF"],
            true,
        );

        let bodies = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let bodies_cb = Arc::clone(&bodies);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        let session = SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            20,
            "ua".into(),
            details(),
            Box::new(move |_, _, body| {
                bodies_cb.lock().unwrap().push(body);
                let wire = match calls_cb.fetch_add(1, Ordering::Relaxed) {
                    0 => resp1.clone(),
                    _ => resp2.clone(),
                };
                Ok((200, Box::new(io::Cursor::new(wire))))
            }),
            TokenHooks {
                token: Box::new(|_, _| Some("AQID".into())),
                discard: Box::new(|| {}),
            },
            Box::new(|_| Err(SabrError::Refused)),
        );
        let cancel = Arc::new(Cancel::default());
        let mut buf = [0u8; 4096];

        // First call stops mid-segment 1 (at byte 7); remainder 7..14 stays buffered.
        let mut out1 = Vec::new();
        session
            .fetch_range(
                0,
                7,
                &cancel,
                &mut buf,
                |_, s| {
                    out1.extend_from_slice(s);
                    true
                },
                |_| true,
            )
            .unwrap();
        assert_eq!(out1, b"INIT012");
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        // Second call serves 7..14 from leftover, then requests segment 2 with saved run.
        let mut out2 = Vec::new();
        session
            .fetch_range(
                7,
                20,
                &cancel,
                &mut buf,
                |_, s| {
                    out2.extend_from_slice(s);
                    true
                },
                |_| true,
            )
            .unwrap();
        assert_eq!(out2, b"3456789ABCDEF");
        assert_eq!(calls.load(Ordering::Relaxed), 2);

        let recorded = bodies.lock().unwrap();
        let fields = parse_fields(&recorded[1]).unwrap();
        let state_pb = parse_fields(first_bytes(&fields, 1).unwrap()).unwrap();
        assert_eq!(
            first_varint(&state_pb, 28),
            Some(2000),
            "resumes at run.end_ms"
        );
        let buffered = parse_fields(first_bytes(&fields, 3).unwrap()).unwrap();
        assert_eq!(first_varint(&buffered, 4), Some(1), "run.first");
        assert_eq!(first_varint(&buffered, 5), Some(1), "run.last");
    }

    #[test]
    fn consecutive_reads_inside_leftover_make_zero_extra_requests() {
        let mut wire = Vec::new();
        write_segment(
            &mut wire,
            &MediaHeader {
                id: 1,
                itag: 251,
                is_init: false,
                sequence: Some(1),
                start: 0,
                length: 12,
                start_ms: 0,
                duration_ms: 1000,
            },
            &[b"ABCDEFGHIJKL"],
            true,
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        let session = SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            12,
            "ua".into(),
            details(),
            Box::new(move |_, _, _| {
                calls_cb.fetch_add(1, Ordering::Relaxed);
                Ok((200, Box::new(io::Cursor::new(wire.clone()))))
            }),
            TokenHooks {
                token: Box::new(|_, _| Some("AQID".into())),
                discard: Box::new(|| {}),
            },
            Box::new(|_| Err(SabrError::Refused)),
        );
        let cancel = Arc::new(Cancel::default());
        let mut buf = [0u8; 64];

        let mut read = |start, end| {
            let mut out = Vec::new();
            session
                .fetch_range(
                    start,
                    end,
                    &cancel,
                    &mut buf,
                    |_, s| {
                        out.extend_from_slice(s);
                        true
                    },
                    |_| true,
                )
                .unwrap();
            out
        };
        assert_eq!(read(0, 4), b"ABCD");
        assert_eq!(read(4, 8), b"EFGH");
        assert_eq!(read(8, 12), b"IJKL");
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn empty_and_out_of_bounds_ranges_preserve_leftover() {
        let mut wire = Vec::new();
        write_segment(
            &mut wire,
            &MediaHeader {
                id: 1,
                itag: 251,
                is_init: false,
                sequence: Some(1),
                start: 0,
                length: 10,
                start_ms: 0,
                duration_ms: 1000,
            },
            &[b"0123456789"],
            true,
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        let session = SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            10,
            "ua".into(),
            details(),
            Box::new(move |_, _, _| {
                calls_cb.fetch_add(1, Ordering::Relaxed);
                Ok((200, Box::new(io::Cursor::new(wire.clone()))))
            }),
            TokenHooks {
                token: Box::new(|_, _| Some("AQID".into())),
                discard: Box::new(|| {}),
            },
            Box::new(|_| Err(SabrError::Refused)),
        );
        let cancel = Arc::new(Cancel::default());
        let mut buf = [0u8; 64];
        session
            .fetch_range(0, 4, &cancel, &mut buf, |_, _| true, |_| true)
            .unwrap();
        // Empty and past-EOF calls must leave leftover intact.
        session
            .fetch_range(4, 4, &cancel, &mut buf, |_, _| panic!("empty"), |_| true)
            .unwrap();
        session
            .fetch_range(20, 30, &cancel, &mut buf, |_, _| panic!("oob"), |_| true)
            .unwrap();
        let mut rest = Vec::new();
        session
            .fetch_range(
                4,
                10,
                &cancel,
                &mut buf,
                |_, s| {
                    rest.extend_from_slice(s);
                    true
                },
                |_| true,
            )
            .unwrap();
        assert_eq!(rest, b"456789");
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn leftover_cursor_handles_forward_skips_without_reallocation() {
        let data = b"0123456789".to_vec();
        let ptr = data.as_ptr();
        let mut leftover = Leftover {
            start: 100,
            data,
            cursor: 0,
        };
        assert_eq!(leftover.take(90, 105), None, "before start");
        assert_eq!(leftover.take(102, 105), Some(b"234".to_vec()));
        assert_eq!(leftover.start, 105);
        assert_eq!(leftover.cursor, 5);
        assert_eq!(leftover.data.as_ptr(), ptr, "no backing reallocation");
        assert_eq!(leftover.take(107, 120), Some(b"789".to_vec()));
        assert!(leftover.is_empty());
        assert_eq!(leftover.take(110, 120), None);

        // Full consumption moves the buffer out without reallocating or copying.
        let full = b"abcdefghij".to_vec();
        let full_ptr = full.as_ptr();
        let mut leftover = Leftover {
            start: 0,
            data: full,
            cursor: 0,
        };
        let moved = leftover.take(0, 10).unwrap();
        assert_eq!(moved.as_ptr(), full_ptr);
        assert!(leftover.is_empty());
    }

    #[test]
    fn ump_control_buffer_shrinks_after_an_oversized_part() {
        let big = vec![7u8; 20 * 1024];
        let mut wire = Vec::new();
        write_part(&mut wire, part::CONTEXT_UPDATE, &big);
        write_part(&mut wire, part::CONTEXT_UPDATE, b"small");
        let mut ump = StreamingUmp::default();
        assert_eq!(
            ump_steps(&mut ump, &wire).unwrap(),
            [
                (part::CONTEXT_UPDATE, 0, big),
                (part::CONTEXT_UPDATE, 0, b"small".to_vec())
            ]
        );
        // The next control header gives the 20 KiB back instead of holding it while streaming.
        assert!(ump.part_buf.capacity() <= 16 * 1024);
    }

    #[test]
    fn session_segments_caps_at_4096_and_supports_backward_seeks() {
        let session = SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            1_000_000,
            "ua".into(),
            details(),
            Box::new(|_, _, _| panic!("unused")),
            TokenHooks {
                token: Box::new(|_, _| None),
                discard: Box::new(|| {}),
            },
            Box::new(|_| Err(SabrError::Refused)),
        );
        {
            let mut state = session.lock();
            for seq in 0..(MAX_SEGMENTS as i64 + 32) {
                state.record_segment(seq * 100, 100, seq * 1000);
            }
            assert_eq!(state.segments.len(), MAX_SEGMENTS);
            assert!(!state.segments.contains_key(&0));
            assert!(
                state
                    .segments
                    .contains_key(&((MAX_SEGMENTS as i64 + 31) * 100))
            );
        }
        // Backward seeks past 256 segments still resolve directly in O(log n).
        assert_eq!(session.start_ms(500 * 100 + 50), 500 * 1000);

        // Inserting an earlier seek target when full evicts the oldest key rather than the new one.
        {
            let mut state = session.lock();
            state.record_segment(0, 100, 0);
            assert_eq!(state.segments.len(), MAX_SEGMENTS);
            assert!(state.segments.contains_key(&0));
        }
        assert_eq!(session.start_ms(50), 0);
    }

    #[test]
    fn superseded_delivery_id_never_overwrites_newer_leftover_or_continuation() {
        let session = SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            100,
            "ua".into(),
            details(),
            Box::new(|_, _, _| panic!("unused")),
            TokenHooks {
                token: Box::new(|_, _| None),
                discard: Box::new(|| {}),
            },
            Box::new(|_| Err(SabrError::Refused)),
        );
        let cancel = Arc::new(Cancel::default());
        {
            let mut state = session.lock();
            state.delivery_id = 2;
            state.leftover = Some(Leftover {
                start: 50,
                data: b"NEW".to_vec(),
                cursor: 0,
            });
            state.continuation = Some(Continuation {
                run: Run {
                    first: 5,
                    last: 5,
                    start_ms: 5000,
                    end_ms: 6000,
                },
                byte_end: 53,
            });
        }
        // Stale delivery 1 tries to save over delivery 2.
        session.save_continuation(
            Some(Run {
                first: 1,
                last: 1,
                start_ms: 0,
                end_ms: 1000,
            }),
            Some(10),
            Some(Leftover {
                start: 4,
                data: b"OLD".to_vec(),
                cursor: 0,
            }),
            1,
            &cancel,
        );
        let state = session.lock();
        assert_eq!(state.leftover.as_ref().unwrap().data, b"NEW");
        assert_eq!(state.continuation.as_ref().unwrap().byte_end, 53);
    }

    #[test]
    fn unrelated_media_header_and_earlier_media_end_do_not_cut_off_boundary_drain() {
        let mut wire = Vec::new();
        // Start init segment (id 1) without ending it yet.
        write_segment(
            &mut wire,
            &MediaHeader {
                id: 1,
                itag: 251,
                is_init: true,
                sequence: None,
                start: 0,
                length: 4,
                start_ms: 0,
                duration_ms: 0,
            },
            &[b"INIT"],
            false,
        );
        // Start audio segment (id 2), crossing requested end=6, then interleave video header + init MEDIA_END.
        write_segment(
            &mut wire,
            &MediaHeader {
                id: 2,
                itag: 251,
                is_init: false,
                sequence: Some(1),
                start: 4,
                length: 8,
                start_ms: 0,
                duration_ms: 1000,
            },
            &[b"AB"],
            false,
        );
        let video_hdr = media_header_pb(&MediaHeader {
            id: 99,
            itag: 248,
            is_init: false,
            sequence: Some(1),
            start: 0,
            length: 100,
            start_ms: 0,
            duration_ms: 1000,
        });
        write_part(&mut wire, part::MEDIA_HEADER, &video_hdr);
        let mut init_end = Vec::new();
        write_ump_varint(&mut init_end, 1);
        write_part(&mut wire, part::MEDIA_END, &init_end);
        // Remaining bytes of segment 2 followed by its MEDIA_END.
        let mut tail = Vec::new();
        write_ump_varint(&mut tail, 2);
        tail.extend_from_slice(b"CDEFGH");
        write_part(&mut wire, part::MEDIA, &tail);
        let mut seg_end = Vec::new();
        write_ump_varint(&mut seg_end, 2);
        write_part(&mut wire, part::MEDIA_END, &seg_end);

        let session = SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            12,
            "ua".into(),
            details(),
            Box::new(move |_, _, _| Ok((200, Box::new(io::Cursor::new(wire.clone()))))),
            TokenHooks {
                token: Box::new(|_, _| Some("AQID".into())),
                discard: Box::new(|| {}),
            },
            Box::new(|_| Err(SabrError::Refused)),
        );
        let cancel = Arc::new(Cancel::default());
        let mut buf = [0u8; 64];
        let mut out = Vec::new();
        session
            .fetch_range(
                0,
                6,
                &cancel,
                &mut buf,
                |_, s| {
                    out.extend_from_slice(s);
                    true
                },
                |_| true,
            )
            .unwrap();
        assert_eq!(out, b"INITAB");
        let state = session.lock();
        assert_eq!(state.leftover.as_ref().unwrap().data, b"CDEFGH");
        assert_eq!(state.continuation.as_ref().unwrap().byte_end, 12);
    }

    #[test]
    fn parked_active_stream_drains_subsequent_segments_without_extra_post() {
        assert_eq!(
            read_on_after_park(false),
            (b"EFGHIJKL".to_vec(), 1),
            "second segment drained from parked H2 stream with zero extra POST"
        );
    }

    #[test]
    fn dropped_parked_stream_is_never_resumed() {
        assert_eq!(read_on_after_park(true), (b"EFGHIJKL".to_vec(), 2));
    }

    /// Reads 0..4 of two 6-byte segments, then 4..12, returning the second read and POST count.
    fn read_on_after_park(drop_parked: bool) -> (Vec<u8>, usize) {
        let mut wire = Vec::new();
        write_segment(
            &mut wire,
            &MediaHeader {
                id: 1,
                itag: 251,
                is_init: false,
                sequence: Some(1),
                start: 0,
                length: 6,
                start_ms: 0,
                duration_ms: 1000,
            },
            &[b"ABCDEF"],
            true,
        );
        write_segment(
            &mut wire,
            &MediaHeader {
                id: 2,
                itag: 251,
                is_init: false,
                sequence: Some(2),
                start: 6,
                length: 6,
                start_ms: 1000,
                duration_ms: 1000,
            },
            &[b"GHIJKL"],
            true,
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        let session = SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            12,
            "ua".into(),
            details(),
            Box::new(move |_, _, _| {
                calls_cb.fetch_add(1, Ordering::Relaxed);
                Ok((200, Box::new(io::Cursor::new(wire.clone()))))
            }),
            TokenHooks {
                token: Box::new(|_, _| Some("AQID".into())),
                discard: Box::new(|| {}),
            },
            Box::new(|_| Err(SabrError::Refused)),
        );
        let cancel = Arc::new(Cancel::default());
        // Tiny 3-byte read buffer forces StreamingUmp across every varint & payload boundary.
        let mut buf = [0u8; 3];
        let mut out1 = Vec::new();
        session
            .fetch_range(
                0,
                4,
                &cancel,
                &mut buf,
                |_, s| {
                    out1.extend_from_slice(s);
                    true
                },
                |_| true,
            )
            .unwrap();
        assert_eq!(out1, b"ABCD");
        assert!(
            session.lock().active.is_some(),
            "the first read parks its stream"
        );
        if drop_parked {
            session.drop_parked();
        }

        let mut out2 = Vec::new();
        session
            .fetch_range(
                4,
                12,
                &cancel,
                &mut buf,
                |_, s| {
                    out2.extend_from_slice(s);
                    true
                },
                |_| true,
            )
            .unwrap();
        (out2, calls.load(Ordering::Relaxed))
    }

    #[test]
    fn mid_segment_resume_preserves_continuation_and_resets_reloads_after_progress() {
        // Mid-segment resume when `at` falls inside the next recorded segment after `cont.byte_end`.
        let mut wire1 = Vec::new();
        write_segment(
            &mut wire1,
            &MediaHeader {
                id: 1,
                itag: 251,
                is_init: false,
                sequence: Some(1),
                start: 0,
                length: 6,
                start_ms: 0,
                duration_ms: 1000,
            },
            &[b"ABCDEF"],
            true,
        );
        write_segment(
            &mut wire1,
            &MediaHeader {
                id: 2,
                itag: 251,
                is_init: false,
                sequence: Some(2),
                start: 6,
                length: 6,
                start_ms: 1000,
                duration_ms: 1000,
            },
            &[b"GHIJKL"],
            true,
        );

        let seen_runs = Arc::new(Mutex::new(Vec::<Option<Run>>::new()));
        let seen_cb = Arc::clone(&seen_runs);
        let step = Arc::new(AtomicUsize::new(0));
        let step_cb = Arc::clone(&step);
        let reloads = Arc::new(AtomicUsize::new(0));
        let reloads_cb = Arc::clone(&reloads);
        let session = SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            12,
            "ua".into(),
            details(),
            Box::new(move |_, _, body| {
                let n = step_cb.fetch_add(1, Ordering::Relaxed);
                // Record whether the client carried a buffered range (field 3 in SabrRequest).
                let has_buffered =
                    iter_fields(&body).any(|f| matches!(f, Ok((3, PbValue::Bytes(_)))));
                seen_cb.lock().unwrap().push(has_buffered.then_some(Run {
                    first: 1,
                    last: 1,
                    start_ms: 0,
                    end_ms: 1000,
                }));
                match n {
                    0 => Ok((403, Box::new(io::Cursor::new(Vec::new())))),
                    1 => Ok((403, Box::new(io::Cursor::new(Vec::new())))),
                    _ => Ok((200, Box::new(io::Cursor::new(wire1.clone())))),
                }
            }),
            TokenHooks {
                token: Box::new(|_, _| Some("AQID".into())),
                discard: Box::new(|| {}),
            },
            Box::new(move |_| {
                reloads_cb.fetch_add(1, Ordering::Relaxed);
                Ok((
                    "https://rr2.googlevideo.com/videoplayback".into(),
                    details(),
                ))
            }),
        );
        let cancel = Arc::new(Cancel::default());
        let mut buf = [0u8; 64];
        let mut out = Vec::new();
        // Two 403s trigger two reloads before succeeding on attempt 3.
        session
            .fetch_range(
                0,
                6,
                &cancel,
                &mut buf,
                |_, s| {
                    out.extend_from_slice(s);
                    true
                },
                |_| true,
            )
            .unwrap();
        assert_eq!(out, b"ABCDEF");
        assert_eq!(reloads.load(Ordering::Relaxed), 2);

        // Drop parked stream, record segment 2, and seek mid-segment (byte 8 inside [6, 12)).
        session.drop_parked();
        session.lock().record_segment(6, 6, 1000);
        let mut out2 = Vec::new();
        session
            .fetch_range(
                8,
                12,
                &cancel,
                &mut buf,
                |_, s| {
                    out2.extend_from_slice(s);
                    true
                },
                |_| true,
            )
            .unwrap();
        assert_eq!(out2, b"IJKL");
        assert!(
            seen_runs.lock().unwrap().last().unwrap().is_some(),
            "mid-segment seek kept continuation run"
        );
    }
}
